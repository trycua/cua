// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Linux enforcement of [`cua_driver_core::security_prompt`]: refuses agent
//! input while a polkit authentication agent or desktop credential prompt is
//! active on screen or targeted directly (unless the dispatch boundary stamped
//! `PromptInput::Allow` in unrestricted mode).

use async_trait::async_trait;
use cua_driver_core::{
    protocol::ToolResult,
    security_prompt::{self, PromptInput, PromptOwner},
    tool::{Tool, ToolDef},
};
use serde_json::Value;

use crate::x11::WindowInfo;

/// Resolve the executable basename for `pid` from `/proc/<pid>/exe`, falling
/// back to `/proc/<pid>/cmdline` argv[0] and then `/proc/<pid>/comm`.
/// Reading `exe` / `cmdline` avoids the kernel's 15-byte `comm` truncation
/// (`polkit-gnome-au`), while `linux_prompt_owner` also matches truncated
/// 15-byte `comm` prefixes when `exe`/`cmdline` are restricted.
pub fn process_name_for_pid(pid: u32) -> Option<String> {
    if let Ok(exe) = std::fs::read_link(format!("/proc/{pid}/exe")) {
        if let Some(name) = exe.file_name().and_then(|n| n.to_str()) {
            let trimmed = name.trim_end_matches(" (deleted)").trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    if let Ok(raw) = std::fs::read(format!("/proc/{pid}/cmdline")) {
        if let Some(argv0) = raw.split(|&b| b == 0).next().filter(|s| !s.is_empty()) {
            if let Ok(s) = std::str::from_utf8(argv0) {
                let base = s.rsplit('/').next().unwrap_or(s).trim();
                if !base.is_empty() {
                    return Some(base.to_owned());
                }
            }
        }
    }
    std::fs::read_to_string(format!("/proc/{pid}/comm"))
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

/// Return the matching security-prompt owner label for `pid` / `app_name`.
pub fn prompt_owner_for(pid: Option<u32>, app_name: Option<&str>) -> Option<String> {
    let proc_name = pid.and_then(process_name_for_pid);
    if security_prompt::linux_prompt_owner(app_name, proc_name.as_deref()) == PromptOwner::Always {
        return proc_name
            .or_else(|| app_name.map(str::to_owned))
            .or_else(|| Some("polkit".to_owned()));
    }
    None
}

fn prompt_owner_for_window(win: &WindowInfo) -> Option<String> {
    prompt_owner_for(win.pid, Some(win.app_name.as_str()))
}

fn point_in_window(win: &WindowInfo, x: f64, y: f64) -> bool {
    win.is_on_screen
        && win.width > 0
        && win.height > 0
        && x >= f64::from(win.x)
        && y >= f64::from(win.y)
        && x < f64::from(win.x) + f64::from(win.width)
        && y < f64::from(win.y) + f64::from(win.height)
}

/// Whether any Linux polkit / credential prompt window is currently on screen.
/// Fails closed (`true`) when window enumeration fails on an attested session.
pub fn security_prompt_on_screen() -> bool {
    match crate::wayland::list_windows_checked(None) {
        Ok(windows) => windows
            .into_iter()
            .any(|w| w.is_on_screen && prompt_owner_for_window(&w).is_some()),
        Err(error) => {
            tracing::warn!("linux security prompt check failed closed: {error:#}");
            true
        }
    }
}

fn desktop_points(args: &Value) -> Vec<(f64, f64)> {
    let mut pts = Vec::new();
    if let (Some(x), Some(y)) = (
        args.get("x").and_then(Value::as_f64),
        args.get("y").and_then(Value::as_f64),
    ) {
        pts.push((x, y));
    }
    if let (Some(x), Some(y)) = (
        args.get("from_x").and_then(Value::as_f64),
        args.get("from_y").and_then(Value::as_f64),
    ) {
        pts.push((x, y));
    }
    if let (Some(x), Some(y)) = (
        args.get("to_x").and_then(Value::as_f64),
        args.get("to_y").and_then(Value::as_f64),
    ) {
        pts.push((x, y));
    }
    pts
}

fn check_input_args_with_windows(
    args: &Value,
    windows: anyhow::Result<Vec<WindowInfo>>,
    frame_origin: (i32, i32),
) -> Option<ToolResult> {
    if PromptInput::from_args(args) == PromptInput::Allow {
        return None;
    }

    if let Some(pid) = args
        .get("pid")
        .and_then(Value::as_u64)
        .and_then(|p| u32::try_from(p).ok())
    {
        if let Some(owner) = prompt_owner_for(Some(pid), None) {
            return Some(security_prompt::refusal(&owner));
        }
    }

    let windows = match windows {
        Ok(ws) => ws,
        Err(error) => {
            tracing::warn!("linux security prompt window enumeration failed closed: {error:#}");
            return Some(security_prompt::refusal(
                "linux_security_prompt_enumeration_unavailable",
            ));
        }
    };

    // Refuse ALL input while any polkit/credential prompt is visible on screen
    // (stops keyboard grabs, overlapping prompts, and pid/window-scoped bypasses).
    if let Some(owner) = windows
        .iter()
        .filter(|w| w.is_on_screen)
        .find_map(prompt_owner_for_window)
    {
        return Some(security_prompt::refusal(&owner));
    }

    let wid = args.get("window_id").and_then(Value::as_u64);
    if let Some(target_wid) = wid {
        if let Some(owner) = windows
            .iter()
            .find(|w| w.xid == target_wid)
            .and_then(prompt_owner_for_window)
        {
            return Some(security_prompt::refusal(&owner));
        }
    }

    let is_desktop_scope = args.get("scope").and_then(Value::as_str) == Some("desktop")
        || (args.get("pid").is_none() && wid.is_none());
    if is_desktop_scope {
        let (ox, oy) = (f64::from(frame_origin.0), f64::from(frame_origin.1));
        for (px, py) in desktop_points(args) {
            let (lx, ly) = (px + ox, py + oy);
            if let Some(owner) = windows
                .iter()
                .filter(|w| point_in_window(w, lx, ly))
                .find_map(prompt_owner_for_window)
            {
                return Some(security_prompt::refusal(&owner));
            }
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
    let windows = crate::wayland::list_windows_checked(None);
    let origin = crate::wayland::desktop_frame_origin();
    check_input_args_with_windows(args, windows, origin)
}

/// Tool wrapper that enforces [`check_input_args`] before delegating to an
/// input tool on Linux.
pub struct SecurityPromptGuardTool<T: Tool> {
    inner: T,
}

impl<T: Tool> SecurityPromptGuardTool<T> {
    pub fn new(inner: T) -> Self {
        Self { inner }
    }
}

#[async_trait]
impl<T: Tool + Send + Sync> Tool for SecurityPromptGuardTool<T> {
    fn def(&self) -> &ToolDef {
        self.inner.def()
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        let check_args = args.clone();
        match tokio::task::spawn_blocking(move || check_input_args(&check_args)).await {
            Ok(Some(refused)) => return refused,
            Ok(None) => {}
            Err(err) => {
                tracing::error!("linux security prompt guard task failed closed: {err}");
                return security_prompt::refusal("linux_security_prompt_check_failed");
            }
        }
        self.inner.invoke(args).await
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

    #[test]
    fn unrestricted_allow_arg_bypasses_check() {
        let args = json!({
            "scope": "desktop",
            "x": 100,
            "y": 100,
            "_security_prompt_input_allowed": true,
        });
        assert!(
            check_input_args_with_windows(&args, Err(anyhow::anyhow!("boom")), (0, 0)).is_none()
        );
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
        assert!(prompt_owner_for(None, Some("kitty")).is_none());
    }

    #[test]
    fn fails_closed_when_window_enumeration_errors() {
        let args = json!({"pid": 1234, "window_id": 9, "x": 10, "y": 10});
        let refused =
            check_input_args_with_windows(&args, Err(anyhow::anyhow!("ipc timeout")), (0, 0));
        assert!(refused.is_some());
    }

    #[test]
    fn refuses_pid_scoped_input_while_polkit_prompt_is_on_screen() {
        let args = json!({"pid": 999999, "window_id": 42, "text": "hello"});
        let windows = vec![
            sample_window(42, "kitty", 0, 0, true),
            sample_window(77, "polkit-gnome-authentication-agent-1", 500, 300, true),
        ];
        let refused = check_input_args_with_windows(&args, Ok(windows), (0, 0));
        assert!(refused.is_some());
    }

    #[test]
    fn applies_negative_desktop_frame_origin_before_hit_test() {
        // Off-screen check still validates window_id targeting; on-screen negative
        // layout coordinates (-1800, 100) correspond to desktop-frame (120, 100)
        // when the left monitor sits at x = -1920.
        let win = sample_window(55, "pinentry-qt", -1850, 50, true);
        assert!(point_in_window(&win, 120.0 + (-1920.0), 100.0));
        let args = json!({"scope": "desktop", "x": 120, "y": 100});
        let refused = check_input_args_with_windows(&args, Ok(vec![win]), (-1920, 0));
        assert!(refused.is_some());
    }

    #[test]
    fn refuses_window_id_targeting_offscreen_prompt() {
        let win = sample_window(88, "polkit-kde-authentication-agent-1", 0, 0, false);
        let args = json!({"window_id": 88, "text": "secret"});
        let refused = check_input_args_with_windows(&args, Ok(vec![win]), (0, 0));
        assert!(refused.is_some());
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
            .invoke(json!({"x": 10, "y": 10, "_security_prompt_input_allowed": true}))
            .await;
        assert_ne!(res.is_error, Some(true));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}
