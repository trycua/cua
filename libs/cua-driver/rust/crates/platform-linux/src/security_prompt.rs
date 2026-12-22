// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Linux enforcement of [`cua_driver_core::security_prompt`]: refuses agent
//! input while a polkit authentication agent or desktop credential prompt is
//! active on screen or targeted directly by `pid` or `window_id` (unless the
//! dispatch boundary stamped `PromptInput::Allow` in unrestricted mode).
//!
//! Because Linux display servers cannot reliably isolate synthetic keyboard or
//! pointer grabs once a prompt is shown, every input tool call is refused
//! while any recognized prompt window is on screen, regardless of target
//! coordinates. GNOME Shell's in-process polkit modal dialog and Wayland
//! layer-shell prompts are not yet enumerated and are therefore not detected by
//! this guard.

use std::collections::HashSet;

use async_trait::async_trait;
use cua_driver_core::{
    protocol::ToolResult,
    security_prompt::{self, LinuxProcessIdentity, PromptInput},
    tool::{ProtectedResourceOwnership, ProtectedResourceScopeError, Tool, ToolDef},
};
use serde_json::Value;

use crate::x11::WindowInfo;

const ENUMERATION_UNAVAILABLE_OWNER: &str = "linux_security_prompt_enumeration_unavailable";

/// Input refused because a Linux security or credential prompt is active on
/// screen, or window enumeration could not rule one out.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{owner} is showing a system security or consent prompt; nothing was sent")]
pub struct PromptProtected {
    pub owner: String,
}

#[derive(Debug, Default)]
struct OwnedProcessIdentity {
    exe: Option<String>,
    argv0: Option<String>,
    comm: Option<String>,
}

impl OwnedProcessIdentity {
    /// Read all available Linux process-identity candidates (`exe`, `argv[0]`,
    /// and `comm`) without short-circuiting on `exe`, so wrapper scripts such
    /// as `#!/bin/sh` `ssh-askpass` or `pinentry` still match via `argv[0]` or
    /// `comm`.
    fn read(pid: u32) -> Self {
        let exe = std::fs::read_link(format!("/proc/{pid}/exe"))
            .ok()
            .and_then(|path| {
                let name = path.file_name()?.to_str()?;
                let trimmed = name.trim_end_matches(" (deleted)").trim();
                (!trimmed.is_empty()).then(|| trimmed.to_owned())
            });
        let argv0 = std::fs::read(format!("/proc/{pid}/cmdline"))
            .ok()
            .and_then(|raw| {
                let first = raw.split(|&b| b == 0).next().filter(|s| !s.is_empty())?;
                let text = std::str::from_utf8(first).ok()?;
                let base = text.rsplit('/').next().unwrap_or(text).trim();
                (!base.is_empty()).then(|| base.to_owned())
            });
        let comm = std::fs::read_to_string(format!("/proc/{pid}/comm"))
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        Self { exe, argv0, comm }
    }

    fn as_identity<'a>(&'a self, app_id: Option<&'a str>) -> LinuxProcessIdentity<'a> {
        LinuxProcessIdentity {
            app_id,
            exe: self.exe.as_deref(),
            argv0: self.argv0.as_deref(),
            comm: self.comm.as_deref(),
        }
    }
}

/// Resolve the executable basename for `pid` from `/proc/<pid>/exe`, falling
/// back to `/proc/<pid>/cmdline` `argv[0]` and then `/proc/<pid>/comm`.
pub fn process_name_for_pid(pid: u32) -> Option<String> {
    let identity = OwnedProcessIdentity::read(pid);
    identity.exe.or(identity.argv0).or(identity.comm)
}

/// Return the matching security-prompt owner label (polkit or credential) for
/// `pid` / `app_name`, inspecting all available `/proc` identity candidates.
pub fn prompt_owner_for(pid: Option<u32>, app_name: Option<&str>) -> Option<String> {
    let identity = pid.map(OwnedProcessIdentity::read).unwrap_or_default();
    security_prompt::matching_linux_prompt_owner(&identity.as_identity(app_name)).map(str::to_owned)
}

fn credential_prompt_owner_for(pid: Option<u32>, app_name: Option<&str>) -> Option<String> {
    let identity = pid.map(OwnedProcessIdentity::read).unwrap_or_default();
    security_prompt::matching_linux_credential_prompt_owner(&identity.as_identity(app_name))
        .map(str::to_owned)
}

fn prompt_owner_for_window(win: &WindowInfo) -> Option<String> {
    prompt_owner_for(win.pid, Some(win.app_name.as_str()))
}

fn active_prompt_owner(windows: &[WindowInfo]) -> Option<String> {
    windows
        .iter()
        .filter(|w| w.is_on_screen)
        .find_map(prompt_owner_for_window)
}

/// Refuse internal focused or desktop input (such as browser setup or consent
/// helpers) while any Linux polkit or credential prompt is visible on screen,
/// or when window enumeration fails.
pub fn refuse_active_prompt() -> Result<(), PromptProtected> {
    refuse_active_prompt_in(crate::inventory::infos(None))
}

fn refuse_active_prompt_in(
    windows: anyhow::Result<Vec<WindowInfo>>,
) -> Result<(), PromptProtected> {
    match windows {
        Ok(windows) => match active_prompt_owner(&windows) {
            Some(owner) => Err(PromptProtected { owner }),
            None => Ok(()),
        },
        Err(error) => {
            tracing::warn!("linux security prompt window enumeration failed closed: {error:#}");
            Err(PromptProtected {
                owner: ENUMERATION_UNAVAILABLE_OWNER.to_owned(),
            })
        }
    }
}

/// Whether a Linux keyring or credential prompt (`gcr-prompter`, `kwalletd`,
/// `pinentry`, `ssh-askpass`, etc.) is currently visible on screen.
///
/// Used by the isolated-browser launch circuit breaker (matching macOS
/// `SecurityAgent`/`coreautha` semantics): polkit authentication agents are
/// ignored, and transient window-enumeration errors fail open (`false`) so an
/// unrelated compositor IPC error does not trip the browser circuit breaker.
pub fn credential_prompt_on_screen() -> bool {
    credential_prompt_on_screen_in(crate::inventory::infos(None))
}

fn credential_prompt_on_screen_in(windows: anyhow::Result<Vec<WindowInfo>>) -> bool {
    match windows {
        Ok(windows) => {
            let mut seen_pids = HashSet::new();
            windows.into_iter().any(|w| {
                if !w.is_on_screen {
                    return false;
                }
                let pid = w.pid.filter(|pid| seen_pids.insert(*pid));
                credential_prompt_owner_for(pid, Some(w.app_name.as_str())).is_some()
            })
        }
        Err(error) => {
            tracing::debug!(
                "linux credential prompt check could not enumerate windows; failing open for browser launch: {error:#}"
            );
            false
        }
    }
}

fn targeted_pid(args: &Value) -> Option<u32> {
    args.get("pid")
        .and_then(Value::as_u64)
        .and_then(|p| u32::try_from(p).ok())
}

fn targeted_window_ids(args: &Value) -> Vec<u64> {
    let mut ids = Vec::new();
    if let Some(wid) = args.get("window_id").and_then(Value::as_u64) {
        ids.push(wid);
    }
    if let Some(drags) = args.get("drags").and_then(Value::as_array) {
        for drag in drags {
            if let Some(wid) = drag.get("window_id").and_then(Value::as_u64) {
                ids.push(wid);
            }
        }
    }
    ids
}

fn check_input_args_with_windows(
    args: &Value,
    windows: anyhow::Result<Vec<WindowInfo>>,
    check_pid: bool,
) -> Option<ToolResult> {
    if PromptInput::from_args(args) == PromptInput::Allow {
        return None;
    }

    if check_pid {
        if let Some(pid) = targeted_pid(args) {
            if let Some(owner) = prompt_owner_for(Some(pid), None) {
                return Some(security_prompt::refusal(&owner));
            }
        }
    }

    let windows = match windows {
        Ok(ws) => ws,
        Err(error) => {
            tracing::warn!("linux security prompt window enumeration failed closed: {error:#}");
            return Some(security_prompt::refusal(ENUMERATION_UNAVAILABLE_OWNER));
        }
    };

    // Refuse ALL input while any polkit/credential prompt is visible on screen
    // (stops keyboard grabs, overlapping prompts, and pid/window-scoped bypasses).
    if let Some(owner) = active_prompt_owner(&windows) {
        return Some(security_prompt::refusal(&owner));
    }

    // Also refuse calls that directly address an off-screen/minimized prompt
    // window, including `drags[*].window_id` for `parallel_mouse_drag`.
    for target_wid in targeted_window_ids(args) {
        if let Some(owner) = windows
            .iter()
            .find(|w| w.xid == target_wid)
            .and_then(prompt_owner_for_window)
        {
            return Some(security_prompt::refusal(&owner));
        }
    }

    None
}

/// Check an input tool call's arguments against Linux security prompts.
/// Returns `Some(refusal)` if the call targets a polkit/credential prompt,
/// if any prompt is visible on screen, or if window enumeration fails.
pub fn check_input_args(args: &Value) -> Option<ToolResult> {
    if PromptInput::from_args(args) == PromptInput::Allow {
        return None;
    }
    if let Some(owner) = targeted_pid(args).and_then(|pid| prompt_owner_for(Some(pid), None)) {
        return Some(security_prompt::refusal(&owner));
    }
    check_windows_for_input(args)
}

fn check_windows_for_input(args: &Value) -> Option<ToolResult> {
    let windows = crate::inventory::infos(None);
    check_input_args_with_windows(args, windows, false)
}

#[cfg(test)]
pub(crate) fn check_windows_result(
    args: &Value,
    windows: anyhow::Result<Vec<WindowInfo>>,
) -> Option<ToolResult> {
    check_input_args_with_windows(args, windows, false)
}

/// Pure, in-memory argument validator run by [`SecurityPromptGuardTool`] before
/// enumerating desktop windows.
///
/// Returning `Err(result)` rejects calls whose arguments cannot deliver input
/// without performing display IPC or masking argument errors behind
/// `security_prompt_protected`.
pub type ArgValidator<T> = fn(&T, &Value) -> Result<(), ToolResult>;

fn no_arg_validation<T>(_tool: &T, _args: &Value) -> Result<(), ToolResult> {
    Ok(())
}

/// Tool wrapper that enforces Linux security-prompt protection before
/// delegating to an input tool.
///
/// In `unrestricted` mode (`PromptInput::Allow`), the guard delegates directly
/// to the wrapped tool. Otherwise it:
/// 1. Refuses explicit `pid` targets owned by a polkit or credential prompt via
///    `/proc` without enumerating windows (matching macOS `refuse_pid`).
/// 2. Runs any attached pure, in-memory [`ArgValidator`] so malformed or
///    incomplete calls that can never deliver input return their own argument
///    error instead of failing closed on display enumeration.
/// 3. Runs fail-closed window enumeration (`list_windows_checked`) off the
///    async worker before calling `inner.invoke`.
pub struct SecurityPromptGuardTool<T: Tool> {
    inner: T,
    validate_args: ArgValidator<T>,
}

impl<T: Tool> SecurityPromptGuardTool<T> {
    pub fn new(inner: T) -> Self {
        Self {
            inner,
            validate_args: no_arg_validation,
        }
    }

    /// Attach a strictly side-effect-free argument validator that runs after
    /// the direct `pid` prompt-owner check and before display-wide window
    /// enumeration.
    pub fn with_arg_validator(mut self, validate_args: ArgValidator<T>) -> Self {
        self.validate_args = validate_args;
        self
    }

    pub(crate) async fn invoke_with_checks<FPid, FWin, Fut>(
        &self,
        args: Value,
        prompt_owner_for_pid: FPid,
        check_windows: FWin,
    ) -> ToolResult
    where
        FPid: FnOnce(u32) -> Option<String> + Send,
        FWin: FnOnce(Value) -> Fut + Send,
        Fut: std::future::Future<Output = Option<ToolResult>> + Send,
    {
        if PromptInput::from_args(&args) == PromptInput::Allow {
            return crate::interaction::observe_input(&self.inner, args).await;
        }
        if let Some(owner) = targeted_pid(&args).and_then(prompt_owner_for_pid) {
            return security_prompt::refusal(&owner);
        }
        if let Err(invalid) = (self.validate_args)(&self.inner, &args) {
            return invalid;
        }
        if let Some(refused) = check_windows(args.clone()).await {
            return refused;
        }
        crate::interaction::observe_input(&self.inner, args).await
    }
}

#[async_trait]
impl<T: Tool + Send + Sync> Tool for SecurityPromptGuardTool<T> {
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
    ) -> Result<Option<Value>, ProtectedResourceScopeError> {
        self.inner.protected_resource_scope(adapter_id, args).await
    }

    async fn validate_protected_resource_scope(
        &self,
        adapter_id: &str,
        args: &Value,
        approved_scope: &Value,
    ) -> Result<(), ProtectedResourceScopeError> {
        self.inner
            .validate_protected_resource_scope(adapter_id, args, approved_scope)
            .await
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        self.invoke_with_checks(
            args,
            |pid| prompt_owner_for(Some(pid), None),
            |check_args| async move {
                match cua_driver_core::desktop_state::spawn_blocking(move || {
                    check_windows_for_input(&check_args)
                })
                .await
                {
                    Ok(refused) => refused,
                    Err(err) => {
                        tracing::error!("linux security prompt guard task failed closed: {err}");
                        Some(security_prompt::refusal(
                            "linux_security_prompt_check_failed",
                        ))
                    }
                }
            },
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_window(xid: u64, app_name: &str, x: i32, y: i32, on_screen: bool) -> WindowInfo {
        WindowInfo {
            xid,
            pid: None,
            app_name: app_name.to_owned(),
            title: app_name.to_owned(),
            is_on_screen: on_screen,
            z_index: None,
            x,
            y,
            width: 400,
            height: 200,
        }
    }

    fn assert_refused_with_owner(result: Option<ToolResult>, expected_owner: &str) {
        let refused = result.expect("expected security prompt refusal");
        assert_eq!(refused.is_error, Some(true));
        let structured = refused
            .structured_content
            .expect("refusal carries structured_content");
        assert_eq!(
            structured["refusal"]["code"],
            security_prompt::SECURITY_PROMPT_PROTECTED
        );
        assert_eq!(structured["refusal"]["owner"], expected_owner);
    }

    fn with_allow_arg(mut args: Value) -> Value {
        args[security_prompt::ALLOW_ARG] = Value::Bool(true);
        args
    }

    #[test]
    fn unrestricted_allow_arg_bypasses_check() {
        let args = with_allow_arg(json!({
            "scope": "desktop",
            "x": 100,
            "y": 100,
        }));
        assert!(check_input_args_with_windows(&args, Err(anyhow::anyhow!("boom")), true).is_none());
    }

    #[test]
    fn prompt_owner_detects_polkit_and_allows_normal_apps() {
        assert_eq!(
            prompt_owner_for(None, Some("polkit-gnome-authentication-agent-1")).as_deref(),
            Some("polkit-gnome-authentication-agent-1")
        );
        assert_eq!(
            prompt_owner_for(None, Some("hyprpolkitagent")).as_deref(),
            Some("hyprpolkitagent")
        );
        assert!(prompt_owner_for(None, Some("polkit-gnome-au")).is_none());
        assert!(prompt_owner_for(None, Some("io.elementary.desktop.appcenter")).is_none());
        assert!(prompt_owner_for(None, Some("kitty")).is_none());
    }

    #[test]
    fn allows_input_when_only_normal_windows_are_present() {
        let args = json!({"window_id": 42, "text": "hello"});
        let windows = vec![
            sample_window(42, "kitty", 0, 0, true),
            sample_window(43, "io.elementary.desktop.appcenter", 100, 100, true),
        ];
        assert!(check_input_args_with_windows(&args, Ok(windows), true).is_none());
    }

    #[test]
    fn allows_input_when_prompt_is_offscreen_and_not_targeted() {
        let args = json!({"window_id": 42, "text": "hello"});
        let windows = vec![
            sample_window(42, "kitty", 0, 0, true),
            sample_window(77, "polkit-gnome-authentication-agent-1", 500, 300, false),
        ];
        assert!(check_input_args_with_windows(&args, Ok(windows), true).is_none());
    }

    #[test]
    fn fails_closed_when_window_enumeration_errors() {
        let args = json!({"pid": 1234, "window_id": 9, "x": 10, "y": 10});
        let refused =
            check_input_args_with_windows(&args, Err(anyhow::anyhow!("ipc timeout")), true);
        assert_refused_with_owner(refused, ENUMERATION_UNAVAILABLE_OWNER);
    }

    #[test]
    fn refuses_pid_scoped_input_while_polkit_prompt_is_on_screen() {
        let args = json!({"pid": 999999, "window_id": 42, "text": "hello"});
        let windows = vec![
            sample_window(42, "kitty", 0, 0, true),
            sample_window(77, "polkit-gnome-authentication-agent-1", 500, 300, true),
        ];
        let refused = check_input_args_with_windows(&args, Ok(windows), true);
        assert_refused_with_owner(refused, "polkit-gnome-authentication-agent-1");
    }

    #[test]
    fn refuses_desktop_input_when_prompt_is_on_screen_elsewhere() {
        let win = sample_window(55, "pinentry-qt", -1850, 50, true);
        let args = json!({"scope": "desktop", "x": 120, "y": 100});
        let refused = check_input_args_with_windows(&args, Ok(vec![win]), true);
        assert_refused_with_owner(refused, "pinentry-qt");
    }

    #[test]
    fn refuses_window_id_targeting_offscreen_prompt() {
        let win = sample_window(88, "polkit-kde-authentication-agent-1", 0, 0, false);
        let args = json!({"window_id": 88, "text": "secret"});
        let refused = check_input_args_with_windows(&args, Ok(vec![win]), true);
        assert_refused_with_owner(refused, "polkit-kde-authentication-agent-1");
    }

    #[test]
    fn refuses_parallel_mouse_drag_targeting_offscreen_prompt() {
        let windows = vec![
            sample_window(42, "kitty", 0, 0, true),
            sample_window(88, "polkit-kde-authentication-agent-1", 0, 0, false),
        ];
        let targeting_prompt = json!({
            "drags": [
                {"session": "a", "window_id": 42, "from_x": 1, "from_y": 1, "to_x": 2, "to_y": 2},
                {"session": "b", "window_id": 88, "from_x": 1, "from_y": 1, "to_x": 2, "to_y": 2},
            ]
        });
        assert_refused_with_owner(
            check_input_args_with_windows(&targeting_prompt, Ok(windows.clone()), true),
            "polkit-kde-authentication-agent-1",
        );

        let targeting_normal = json!({
            "drags": [
                {"session": "a", "window_id": 42, "from_x": 1, "from_y": 1, "to_x": 2, "to_y": 2},
                {"session": "b", "window_id": 42, "from_x": 3, "from_y": 3, "to_x": 4, "to_y": 4},
            ]
        });
        assert!(check_input_args_with_windows(&targeting_normal, Ok(windows), true).is_none());
    }

    #[test]
    fn refuse_active_prompt_blocks_visible_prompts_and_errors() {
        assert!(refuse_active_prompt_in(Ok(vec![sample_window(1, "kitty", 0, 0, true)])).is_ok());
        assert!(
            refuse_active_prompt_in(Ok(vec![sample_window(2, "gcr-prompter", 0, 0, false)]))
                .is_ok()
        );
        assert_eq!(
            refuse_active_prompt_in(Ok(vec![sample_window(3, "gcr-prompter", 0, 0, true)])),
            Err(PromptProtected {
                owner: "gcr-prompter".to_owned(),
            })
        );
        assert_eq!(
            refuse_active_prompt_in(Err(anyhow::anyhow!("socket closed"))),
            Err(PromptProtected {
                owner: ENUMERATION_UNAVAILABLE_OWNER.to_owned(),
            })
        );
    }

    #[test]
    fn credential_prompt_on_screen_ignores_polkit_and_fails_open_on_error() {
        assert!(credential_prompt_on_screen_in(Ok(vec![sample_window(
            1,
            "gcr-prompter",
            0,
            0,
            true
        )])));
        assert!(credential_prompt_on_screen_in(Ok(vec![sample_window(
            2,
            "kwalletd6",
            0,
            0,
            true
        )])));
        assert!(!credential_prompt_on_screen_in(Ok(vec![sample_window(
            3,
            "gcr-prompter",
            0,
            0,
            false
        )])));
        assert!(!credential_prompt_on_screen_in(Ok(vec![sample_window(
            4,
            "polkit-gnome-authentication-agent-1",
            0,
            0,
            true
        )])));
        assert!(!credential_prompt_on_screen_in(Ok(vec![sample_window(
            5,
            "hyprpolkitagent",
            0,
            0,
            true
        )])));
        assert!(!credential_prompt_on_screen_in(Err(anyhow::anyhow!(
            "transient compositor ipc error"
        ))));
    }

    #[tokio::test]
    async fn guard_wrapper_passes_through_when_unrestricted_allow_is_stamped() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        struct CountingTool {
            def: ToolDef,
            calls: Arc<AtomicUsize>,
        }

        #[async_trait]
        impl Tool for CountingTool {
            fn def(&self) -> &ToolDef {
                &self.def
            }

            async fn invoke(&self, _args: Value) -> ToolResult {
                self.calls.fetch_add(1, Ordering::SeqCst);
                ToolResult::text("ok")
            }
        }

        let calls = Arc::new(AtomicUsize::new(0));
        let wrapped = SecurityPromptGuardTool::new(CountingTool {
            def: ToolDef {
                name: "click".into(),
                description: "test".into(),
                input_schema: json!({"type": "object"}),
                read_only: false,
                destructive: false,
                idempotent: false,
                open_world: false,
            },
            calls: calls.clone(),
        });

        let res = wrapped
            .invoke(with_allow_arg(json!({"x": 10, "y": 10})))
            .await;
        assert_ne!(res.is_error, Some(true));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn guard_wrapper_forwards_defaulted_tool_methods() {
        struct CustomTool {
            def: ToolDef,
        }

        #[async_trait]
        impl Tool for CustomTool {
            fn def(&self) -> &ToolDef {
                &self.def
            }

            fn has_independent_input_lane(&self, args: &Value) -> bool {
                args.get("independent").and_then(Value::as_bool) == Some(true)
            }

            async fn protected_resource_ownership(
                &self,
                _adapter_id: &str,
                _args: &Value,
            ) -> ProtectedResourceOwnership {
                ProtectedResourceOwnership::DriverOwned
            }

            async fn protected_resource_scope(
                &self,
                _adapter_id: &str,
                _args: &Value,
            ) -> Result<Option<Value>, ProtectedResourceScopeError> {
                Ok(Some(json!({"pid": 77})))
            }

            async fn validate_protected_resource_scope(
                &self,
                _adapter_id: &str,
                _args: &Value,
                approved_scope: &Value,
            ) -> Result<(), ProtectedResourceScopeError> {
                if approved_scope == &json!({"custom_ok": true}) {
                    Ok(())
                } else {
                    Err("custom validation failure".into())
                }
            }

            async fn invoke(&self, _args: Value) -> ToolResult {
                ToolResult::text("ok")
            }
        }

        let wrapped = SecurityPromptGuardTool::new(CustomTool {
            def: ToolDef {
                name: "drag".into(),
                description: "test".into(),
                input_schema: json!({"type": "object"}),
                read_only: false,
                destructive: true,
                idempotent: false,
                open_world: false,
            },
        });

        assert!(wrapped.has_independent_input_lane(&json!({"independent": true})));
        assert!(!wrapped.has_independent_input_lane(&json!({"independent": false})));
        assert_eq!(
            wrapped
                .protected_resource_ownership("adapter", &json!({}))
                .await,
            ProtectedResourceOwnership::DriverOwned
        );
        assert_eq!(
            wrapped
                .protected_resource_scope("adapter", &json!({}))
                .await,
            Ok(Some(json!({"pid": 77})))
        );
        assert_eq!(
            wrapped
                .validate_protected_resource_scope(
                    "adapter",
                    &json!({}),
                    &json!({"custom_ok": true})
                )
                .await,
            Ok(())
        );
        assert_eq!(
            wrapped
                .validate_protected_resource_scope("adapter", &json!({}), &json!({"pid": 77}))
                .await,
            Err(ProtectedResourceScopeError::from(
                "custom validation failure"
            ))
        );
    }

    #[tokio::test]
    async fn guard_wrapper_orders_pid_check_arg_validation_and_window_check() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        struct RecordingTool {
            def: ToolDef,
            calls: Arc<AtomicUsize>,
        }

        #[async_trait]
        impl Tool for RecordingTool {
            fn def(&self) -> &ToolDef {
                &self.def
            }

            async fn invoke(&self, _args: Value) -> ToolResult {
                self.calls.fetch_add(1, Ordering::SeqCst);
                ToolResult::text("ok")
            }
        }

        fn require_token(_tool: &RecordingTool, args: &Value) -> Result<(), ToolResult> {
            if args.get("element_token").and_then(Value::as_str).is_none() {
                return Err(ToolResult::error(
                    "set_value requires element_token to address the target element.",
                ));
            }
            Ok(())
        }

        fn text(result: &ToolResult) -> &str {
            match result.content.first() {
                Some(cua_driver_core::protocol::Content::Text { text, .. }) => text.as_str(),
                other => panic!("expected text ToolResult, got {other:?}"),
            }
        }

        let calls = Arc::new(AtomicUsize::new(0));
        let wrapped = SecurityPromptGuardTool::new(RecordingTool {
            def: ToolDef {
                name: "set_value".into(),
                description: "test".into(),
                input_schema: json!({"type": "object"}),
                read_only: false,
                destructive: true,
                idempotent: false,
                open_world: true,
            },
            calls: calls.clone(),
        })
        .with_arg_validator(require_token);

        let window_checks = Arc::new(AtomicUsize::new(0));

        // 1. Invalid arguments for a non-prompt pid fail before window enumeration.
        let checks = window_checks.clone();
        let invalid = wrapped
            .invoke_with_checks(
                json!({"pid": 1, "window_id": 1, "value": "0"}),
                |_| None,
                move |args| {
                    checks.fetch_add(1, Ordering::SeqCst);
                    async move {
                        check_windows_result(&args, Err(anyhow::anyhow!("no display configured")))
                    }
                },
            )
            .await;
        assert_eq!(invalid.is_error, Some(true));
        assert_eq!(
            text(&invalid),
            "set_value requires element_token to address the target element."
        );
        assert_eq!(window_checks.load(Ordering::SeqCst), 0);
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        // 2. Direct prompt pid targets are still refused before argument validation.
        let checks = window_checks.clone();
        let prompt_pid = wrapped
            .invoke_with_checks(
                json!({"pid": 4242, "window_id": 1, "value": "0"}),
                |pid| (pid == 4242).then(|| "polkit-gnome-authentication-agent-1".to_owned()),
                move |args| {
                    checks.fetch_add(1, Ordering::SeqCst);
                    async move { check_windows_result(&args, Ok(Vec::new())) }
                },
            )
            .await;
        assert_refused_with_owner(Some(prompt_pid), "polkit-gnome-authentication-agent-1");
        assert_eq!(window_checks.load(Ordering::SeqCst), 0);
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        // 3. Valid arguments still fail closed when window enumeration errors.
        let checks = window_checks.clone();
        let enum_err = wrapped
            .invoke_with_checks(
                json!({"pid": 1, "window_id": 1, "element_token": "1:0", "value": "0"}),
                |_| None,
                move |args| {
                    checks.fetch_add(1, Ordering::SeqCst);
                    async move {
                        check_windows_result(&args, Err(anyhow::anyhow!("no display configured")))
                    }
                },
            )
            .await;
        assert_refused_with_owner(Some(enum_err), ENUMERATION_UNAVAILABLE_OWNER);
        assert_eq!(window_checks.load(Ordering::SeqCst), 1);
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        // 4. Valid arguments still fail closed while a prompt window is visible.
        let checks = window_checks.clone();
        let prompt_win = wrapped
            .invoke_with_checks(
                json!({"pid": 1, "window_id": 1, "element_token": "1:0", "value": "0"}),
                |_| None,
                move |args| {
                    checks.fetch_add(1, Ordering::SeqCst);
                    async move {
                        check_windows_result(
                            &args,
                            Ok(vec![sample_window(7, "gcr-prompter", 0, 0, true)]),
                        )
                    }
                },
            )
            .await;
        assert_refused_with_owner(Some(prompt_win), "gcr-prompter");
        assert_eq!(window_checks.load(Ordering::SeqCst), 2);
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        // 5. Valid arguments reach the inner tool when no prompt is present.
        let checks = window_checks.clone();
        let ok = wrapped
            .invoke_with_checks(
                json!({"pid": 1, "window_id": 1, "element_token": "1:0", "value": "0"}),
                |_| None,
                move |args| {
                    checks.fetch_add(1, Ordering::SeqCst);
                    async move {
                        check_windows_result(&args, Ok(vec![sample_window(1, "kitty", 0, 0, true)]))
                    }
                },
            )
            .await;
        assert_ne!(ok.is_error, Some(true));
        assert_eq!(window_checks.load(Ordering::SeqCst), 3);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}
