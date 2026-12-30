// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Linux enforcement of [`cua_driver_core::security_prompt`]: refuses agent
//! input while a polkit authentication agent or desktop credential prompt is
//! active on screen or targeted directly by `pid` or `window_id` (unless the
//! dispatch boundary stamped `PromptInput::Allow` in unrestricted mode).
//!
//! Two kinds of input can only dismiss a prompt and still go through: Escape,
//! and one plain left click by `element_token` on a button of the prompt that
//! declines it ([`prove_press`]). A pixel can't be tied to a button before the
//! press here, so a click by coordinates is refused.
//!
//! Because Linux display servers cannot reliably isolate synthetic keyboard or
//! pointer grabs once a prompt is shown, every other input call is refused
//! while any recognized prompt window is on screen, regardless of target
//! coordinates. GNOME Shell's in-process polkit modal dialog and Wayland
//! layer-shell prompts are not yet enumerated and are therefore not detected by
//! this guard.

use cua_driver_core::{
    command::Target,
    desktop_state::spawn_blocking,
    element_token::ResolvedElement,
    os::{Click, Input, Refusal},
    security_prompt::{self, LinuxProcessIdentity, PromptControl, PromptInput},
};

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

/// Every input is refused while a prompt is visible on screen: that stops
/// keyboard grabs, overlapping prompts, and pid- or window-scoped bypasses. So
/// is a call that names an off-screen prompt window.
///
/// `addressed` says whether the call names a window.
fn owner_among(
    addressed: impl Fn(u64) -> bool,
    windows: anyhow::Result<Vec<WindowInfo>>,
) -> Option<String> {
    let windows = match windows {
        Ok(windows) => windows,
        Err(error) => {
            tracing::warn!("linux security prompt window enumeration failed closed: {error:#}");
            return Some(ENUMERATION_UNAVAILABLE_OWNER.to_owned());
        }
    };
    let on_screen = windows.iter().filter(|window| window.is_on_screen);
    let targeted = windows.iter().filter(|window| addressed(window.xid));
    on_screen.chain(targeted).find_map(prompt_owner_for_window)
}

pub(crate) fn check(target: &Target) -> Result<(), Refusal> {
    // A press that may decline is held to its control by `prove_press`.
    if target.prompt != PromptInput::Refuse {
        return Ok(());
    }
    let owner = target
        .pid
        .and_then(|p| u32::try_from(p).ok())
        .and_then(|p| prompt_owner_for(Some(p), None))
        .or_else(|| {
            owner_among(
                |id| target.addresses_window(id),
                crate::wayland::list_windows_checked(None),
            )
        });
    if let Some(owner) = owner {
        return Err(security_prompt::refusal(&owner));
    }
    Ok(())
}

/// Refuse a [`PromptInput::Decline`] press while a prompt is on screen or
/// addressed, unless it presses a button of the prompt that declines it.
pub(crate) async fn prove_press(input: &Input<crate::os::Native, Click>) -> Result<(), Refusal> {
    let (pid, window) = (input.pid, input.window_id);
    let element = match &input.element {
        ResolvedElement::Element { element, .. } => Some(element.clone()),
        ResolvedElement::None => None,
    };
    spawn_blocking(move || {
        let own = prompt_owner_for((pid != 0).then_some(pid), None);
        let control = || crate::atspi::prompt_control_observed(element.as_ref()?).ok();
        admit_press(own, control, || {
            owner_among(
                |id| window == Some(id),
                crate::wayland::list_windows_checked(None),
            )
        })
    })
    .await
    .map_err(Refusal::task)?
}

/// `own` is the prompt that the press addresses, `control` what it presses
/// there, and `elsewhere` a prompt that is in the way of any other input.
fn admit_press(
    own: Option<String>,
    control: impl FnOnce() -> Option<PromptControl>,
    elsewhere: impl FnOnce() -> Option<String>,
) -> Result<(), Refusal> {
    let owner = match own {
        Some(_) if control().is_some_and(|control| control.declines(&[])) => return Ok(()),
        Some(owner) => Some(owner),
        None => elsewhere(),
    };
    owner.map_or(Ok(()), |owner| Err(security_prompt::refusal(&owner)))
}

/// Refuse a [`PromptInput::Decline`] press on a prompt of `pid` when another
/// element than the proven one owns the point.
pub(crate) fn refuse_redirect(input: PromptInput, pid: u32) -> Result<(), Refusal> {
    match prompt_owner_for(Some(pid), None).filter(|_| input == PromptInput::Decline) {
        Some(owner) => Err(security_prompt::refusal(&owner)),
        None => Ok(()),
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

    fn among(args: &serde_json::Value, windows: anyhow::Result<Vec<WindowInfo>>) -> Option<String> {
        let target = Target::from_args(args);
        owner_among(|id| target.addresses_window(id), windows)
    }

    #[test]
    fn a_press_is_admitted_only_on_a_declining_button_of_the_prompt() {
        let button = |label: &str| {
            let label = Some(label.to_owned());
            move || {
                Some(PromptControl {
                    is_button: true,
                    closes_window: false,
                    label,
                })
            }
        };
        let agent = || Some("hyprpolkitagent".to_owned());
        assert!(admit_press(agent(), button("Cancel"), agent).is_ok());
        assert!(admit_press(agent(), button("Authenticate"), agent).is_err());
        assert!(
            admit_press(agent(), || None, agent).is_err(),
            "a pixel, or a button that can't be read"
        );
        assert!(
            admit_press(None, button("Cancel"), agent).is_err(),
            "another window's Cancel while a prompt is on screen"
        );
        assert!(admit_press(None, button("OK"), || None).is_ok());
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
        assert!(among(&args, Ok(windows)).is_none());
    }

    #[test]
    fn allows_input_when_prompt_is_offscreen_and_not_targeted() {
        let args = json!({"window_id": 42, "text": "hello"});
        let windows = vec![
            sample_window(42, "kitty", 0, 0, true),
            sample_window(77, "polkit-gnome-authentication-agent-1", 500, 300, false),
        ];
        assert!(among(&args, Ok(windows)).is_none());
    }

    #[test]
    fn fails_closed_when_window_enumeration_errors() {
        let args = json!({"pid": 1234, "window_id": 9, "x": 10, "y": 10});
        let refused = among(&args, Err(anyhow::anyhow!("ipc timeout")));
        assert_eq!(refused.as_deref(), Some(ENUMERATION_UNAVAILABLE_OWNER));
    }

    #[test]
    fn refuses_pid_scoped_input_while_polkit_prompt_is_on_screen() {
        let args = json!({"pid": 999999, "window_id": 42, "text": "hello"});
        let windows = vec![
            sample_window(42, "kitty", 0, 0, true),
            sample_window(77, "polkit-gnome-authentication-agent-1", 500, 300, true),
        ];
        let refused = among(&args, Ok(windows));
        assert_eq!(
            refused.as_deref(),
            Some("polkit-gnome-authentication-agent-1")
        );
    }

    #[test]
    fn refuses_desktop_input_when_prompt_is_on_screen_elsewhere() {
        let win = sample_window(55, "pinentry-qt", -1850, 50, true);
        let args = json!({"scope": "desktop", "x": 120, "y": 100});
        let refused = among(&args, Ok(vec![win]));
        assert_eq!(refused.as_deref(), Some("pinentry-qt"));
    }

    #[test]
    fn refuses_window_id_targeting_offscreen_prompt() {
        let win = sample_window(88, "polkit-kde-authentication-agent-1", 0, 0, false);
        let args = json!({"window_id": 88, "text": "secret"});
        let refused = among(&args, Ok(vec![win]));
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
            among(&targeting_prompt, Ok(windows.clone())).as_deref(),
            Some("polkit-kde-authentication-agent-1")
        );

        let targeting_normal = json!({
            "drags": [
                {"session": "a", "window_id": 42, "from_x": 1, "from_y": 1, "to_x": 2, "to_y": 2},
                {"session": "b", "window_id": 42, "from_x": 3, "from_y": 3, "to_x": 4, "to_y": 4},
            ]
        });
        assert!(among(&targeting_normal, Ok(windows)).is_none());
    }
}
