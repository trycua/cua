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

use cua_driver_core::security_prompt::{self, LinuxProcessIdentity};
use serde_json::Value;

use crate::x11::WindowInfo;

const ENUMERATION_UNAVAILABLE_OWNER: &str = "linux_security_prompt_enumeration_unavailable";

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

/// Return the matching security-prompt owner label (polkit or credential) for
/// `pid` / `app_name`, inspecting all available `/proc` identity candidates.
pub fn prompt_owner_for(pid: Option<u32>, app_name: Option<&str>) -> Option<String> {
    let identity = pid.map(OwnedProcessIdentity::read).unwrap_or_default();
    security_prompt::matching_linux_prompt_owner(&identity.as_identity(app_name)).map(str::to_owned)
}

fn prompt_owner_for_window(win: &WindowInfo) -> Option<String> {
    prompt_owner_for(win.pid, Some(win.app_name.as_str()))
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

/// Every input is refused while a prompt is visible on screen: that stops
/// keyboard grabs, overlapping prompts, and pid- or window-scoped bypasses. So
/// is a call that names an off-screen prompt window.
fn owner_among(args: &Value, windows: anyhow::Result<Vec<WindowInfo>>) -> Option<String> {
    let windows = match windows {
        Ok(windows) => windows,
        Err(error) => {
            tracing::warn!("linux security prompt window enumeration failed closed: {error:#}");
            return Some(ENUMERATION_UNAVAILABLE_OWNER.to_owned());
        }
    };
    let targets = targeted_window_ids(args);
    let on_screen = windows.iter().filter(|window| window.is_on_screen);
    let targeted = windows
        .iter()
        .filter(|window| targets.contains(&window.xid));
    on_screen.chain(targeted).find_map(prompt_owner_for_window)
}

pub(crate) fn check(args: &Value) -> Result<(), cua_driver_core::os_backend::Refusal> {
    let owner = args["pid"]
        .as_u64()
        .and_then(|p| u32::try_from(p).ok())
        .and_then(|p| prompt_owner_for(Some(p), None))
        .or_else(|| owner_among(args, crate::wayland::list_windows_checked(None)));
    if let Some(owner) = owner {
        return Err(security_prompt::refusal(&owner));
    }
    Ok(())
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
        assert!(owner_among(&args, Ok(windows)).is_none());
    }

    #[test]
    fn allows_input_when_prompt_is_offscreen_and_not_targeted() {
        let args = json!({"window_id": 42, "text": "hello"});
        let windows = vec![
            sample_window(42, "kitty", 0, 0, true),
            sample_window(77, "polkit-gnome-authentication-agent-1", 500, 300, false),
        ];
        assert!(owner_among(&args, Ok(windows)).is_none());
    }

    #[test]
    fn fails_closed_when_window_enumeration_errors() {
        let args = json!({"pid": 1234, "window_id": 9, "x": 10, "y": 10});
        let refused = owner_among(&args, Err(anyhow::anyhow!("ipc timeout")));
        assert_eq!(refused.as_deref(), Some(ENUMERATION_UNAVAILABLE_OWNER));
    }

    #[test]
    fn refuses_pid_scoped_input_while_polkit_prompt_is_on_screen() {
        let args = json!({"pid": 999999, "window_id": 42, "text": "hello"});
        let windows = vec![
            sample_window(42, "kitty", 0, 0, true),
            sample_window(77, "polkit-gnome-authentication-agent-1", 500, 300, true),
        ];
        let refused = owner_among(&args, Ok(windows));
        assert_eq!(
            refused.as_deref(),
            Some("polkit-gnome-authentication-agent-1")
        );
    }

    #[test]
    fn refuses_desktop_input_when_prompt_is_on_screen_elsewhere() {
        let win = sample_window(55, "pinentry-qt", -1850, 50, true);
        let args = json!({"scope": "desktop", "x": 120, "y": 100});
        let refused = owner_among(&args, Ok(vec![win]));
        assert_eq!(refused.as_deref(), Some("pinentry-qt"));
    }

    #[test]
    fn refuses_window_id_targeting_offscreen_prompt() {
        let win = sample_window(88, "polkit-kde-authentication-agent-1", 0, 0, false);
        let args = json!({"window_id": 88, "text": "secret"});
        let refused = owner_among(&args, Ok(vec![win]));
        assert_eq!(
            refused.as_deref(),
            Some("polkit-kde-authentication-agent-1")
        );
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
        assert_eq!(
            owner_among(&targeting_prompt, Ok(windows.clone())).as_deref(),
            Some("polkit-kde-authentication-agent-1")
        );

        let targeting_normal = json!({
            "drags": [
                {"session": "a", "window_id": 42, "from_x": 1, "from_y": 1, "to_x": 2, "to_y": 2},
                {"session": "b", "window_id": 42, "from_x": 3, "from_y": 3, "to_x": 4, "to_y": 4},
            ]
        });
        assert!(owner_among(&targeting_normal, Ok(windows)).is_none());
    }
}
