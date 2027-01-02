// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The parts of an app's window that another process draws: a System Settings pane is an app
//! extension, an Open or Save panel is an XPC service. A mouse event posted to the app's pid stops
//! in the app. The post succeeds and the control never sees it, so such input is refused, or goes
//! through the real pointer in the foreground.
//!
//! The app presents these parts as its own: `AXUIElementGetPid` names the app for them, and only
//! [`Ax::drawing_pid`] names the helper.

use crate::{
    ax::{
        bindings::{copy_children_limited, element_at_screen_position, element_screen_rect, Ax},
        exact_target::{addressed_or_focused, element_window_id},
    },
    security_prompt,
    windows::{executable_for_pid, front_window_at, OnScreenWindows, PanelRoute},
};
use cua_driver_core::{
    desktop_state::{desktop, spawn_blocking},
    os::Refusal,
    security_prompt::PromptInput,
};
use std::path::Path;

/// The process that draws an element of another app's window.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Drawer {
    pid: i32,
    /// The executable's file name, when mouse events to the app don't reach this process.
    beyond_mouse: Option<String>,
}

impl Drawer {
    /// Who draws `element` of a window of `pid`; `None` for the app itself, which costs no call to
    /// any process, and for a web page.
    pub(crate) fn of(pid: i32, element: &Ax) -> Option<Self> {
        Self::among(pid, element.drawing_pid()?, executable_for_pid)
    }

    fn among(pid: i32, owner: i32, executable: impl FnOnce(i32) -> Option<String>) -> Option<Self> {
        if owner == pid {
            return None;
        }
        let path = executable(owner).unwrap_or_default();
        let path = Path::new(&path);
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        // WebKit's page process gets its mouse events from the app around the page.
        if name.starts_with("com.apple.WebKit.WebContent") {
            return None;
        }
        // An extension lies inside an app, so the innermost bundle counts. An app is not proven to
        // miss the events: the browser behind an installed web app gets them from its window.
        let bundle = path
            .ancestors()
            .skip(1)
            .filter_map(|dir| dir.extension()?.to_str())
            .find(|kind| ["app", "appex", "bundle", "xpc"].contains(kind));
        Some(Self {
            pid: owner,
            beyond_mouse: bundle
                .is_some_and(|kind| kind != "app")
                .then(|| name.into_owned()),
        })
    }

    /// The drawer that runs `executable` as `pid`.
    #[cfg(test)]
    pub(crate) fn running(pid: i32, executable: &str) -> Self {
        Self::among(pid - 1, pid, |_| Some(executable.to_owned())).expect("not a web page")
    }

    /// Hold input for `element` to the prompt rules. The call's own check saw only the app's pid.
    pub(crate) fn admit(&self, prompt: PromptInput, element: &Ax) -> Result<(), Refusal> {
        security_prompt::refuse_pid(prompt, self.pid)?;
        security_prompt::prove_press(prompt, self.pid, **element)
    }

    pub(crate) fn takes_mouse(&self) -> bool {
        self.beyond_mouse.is_none()
    }

    /// Refuse mouse events posted to the app that owns `window` when they can't reach this process.
    pub(crate) fn refuse_mouse(&self, (pid, window): (i32, u32)) -> Result<(), Refusal> {
        self.refuse((pid, Some(window)), "mouse events")
    }

    /// [`Self::refuse_mouse`] for keys posted to the app.
    pub(crate) fn refuse_keys(&self, target: (i32, Option<u32>)) -> Result<(), Refusal> {
        self.refuse(target, "keys")
    }

    fn refuse(&self, (pid, window): (i32, Option<u32>), input: &str) -> Result<(), Refusal> {
        let Some(name) = &self.beyond_mouse else {
            return Ok(());
        };
        Err(Refusal::background(format!(
            "{name} draws this part of the window, and background {input} reach only the app's \
             own process"
        ))
        .reason("helper_process_surface")
        .target(pid as u32, window.map(u64::from)))
    }
}

/// The focused element, and the helper that draws it, when keys posted to the app don't reach it.
/// An Open or Save panel has a [`PanelRoute`] for its keys. Blocks.
pub(crate) fn focused(pid: i32, window: Option<u32>) -> Option<(Ax, Drawer)> {
    let element = addressed_or_focused(pid, window, None)?;
    let drawer = Drawer::of(pid, &element).filter(|drawer| !drawer.takes_mouse())?;
    PanelRoute::find(pid, window, true)
        .is_none()
        .then_some((element, drawer))
}

/// A view that hosts a helper's part has that part as its only child.
const HOSTED_CHILDREN: usize = 4;

/// What a helper draws at a point where the app's hit-test stopped at `host`, a view of its own.
fn hosted_at(pid: i32, host: &Ax, (x, y): (f64, f64)) -> Option<(Ax, Drawer)> {
    let (root, drawer) = unsafe { copy_children_limited(**host, HOSTED_CHILDREN) }
        .into_iter()
        .filter_map(|child| {
            let drawer = Drawer::of(pid, &child).filter(|drawer| !drawer.takes_mouse())?;
            Some((child, drawer))
        })
        .find(|(child, _)| {
            unsafe { element_screen_rect(**child) }.is_some_and(|rect| covers(rect, (x, y)))
        })?;
    let deepest = element_at_screen_position(drawer.pid, x, y)
        .filter(|element| element.drawing_pid() == Some(drawer.pid));
    Some((deepest.unwrap_or(root), drawer))
}

fn covers([left, top, width, height]: [f64; 4], (x, y): (f64, f64)) -> bool {
    (left..left + width).contains(&x) && (top..top + height).contains(&y)
}

/// What an app reports at a point of one of its windows.
#[derive(Debug, Default)]
pub(crate) struct Hit {
    /// The element there, when it says that it is in the window.
    pub(crate) element: Option<Ax>,
    /// Who draws it, when that is another process and the point is proven to be the window's.
    drawer: Option<Drawer>,
}

impl Hit {
    /// Read a screen point, and refuse a security prompt that another process draws there. Blocks.
    pub(crate) fn read(
        prompt: PromptInput,
        (pid, window): (i32, u32),
        (x, y): (f64, f64),
        windows: &mut OnScreenWindows,
    ) -> Result<Self, Refusal> {
        let Some(mut element) = element_at_screen_position(pid, x, y) else {
            return Ok(Self::default());
        };
        // The hit-test can return the element of a sibling window.
        let inside = unsafe { element_window_id(*element) }.is_some_and(|found| found.is(window));
        // Another process can name a window of its own. The app's front window at the point, which
        // the hit-test answered for, decides then.
        let mut drawer = Drawer::of(pid, &element).filter(|_| {
            inside || {
                windows.clear_if_stale_for_snapshot(desktop().snapshot());
                front_window_at(windows.get_or_capture(), pid, x, y) == Some(window)
            }
        });
        if inside && element.drawing_pid() == Some(pid) {
            if let Some((hosted, by)) = hosted_at(pid, &element, (x, y)) {
                (element, drawer) = (hosted, Some(by));
            }
        }
        if let Some(drawer) = &drawer {
            drawer.admit(prompt, &element)?;
        }
        Ok(Self {
            element: inside.then_some(element),
            drawer,
        })
    }

    /// Who draws what is at the point, when that is another process.
    pub(crate) fn into_drawer(self) -> Option<Drawer> {
        self.drawer
    }

    /// For an element that is addressed already.
    pub(crate) fn drawn_by(drawer: Option<Drawer>) -> Self {
        Self {
            element: None,
            drawer,
        }
    }

    /// [`Hit::read`] off the runtime.
    pub(crate) async fn at(
        prompt: PromptInput,
        target: (i32, u32),
        point: (f64, f64),
    ) -> Result<Self, Refusal> {
        spawn_blocking(move || Self::read(prompt, target, point, &mut OnScreenWindows::default()))
            .await
            .map_err(Refusal::task)?
    }

    /// [`Drawer::refuse_mouse`] for what is at the point.
    pub(crate) fn refuse_mouse(&self, target: (i32, u32)) -> Result<(), Refusal> {
        self.drawer
            .as_ref()
            .map_or(Ok(()), |drawer| drawer.refuse_mouse(target))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::security_prompt::fixture::{PromptShown, PROMPT_PID};
    use cua_driver_core::{
        action_record::EscalationKind,
        os::{Effect, RefusalCode},
    };

    const APP: i32 = 10;
    const OTHER: i32 = 20;

    fn drawer(path: &str) -> Option<Drawer> {
        Drawer::among(APP, OTHER, |_| Some(path.to_owned()))
    }

    /// The common click stays free: the app's own element looks nothing up.
    #[test]
    fn the_apps_own_element_is_not_looked_up() {
        assert_eq!(Drawer::among(APP, APP, |_| panic!("looked up")), None);
        let own = std::process::id() as i32;
        assert_eq!(Drawer::of(own, &Ax::app(own).unwrap()), None);
    }

    /// System Settings presents its panes as its own, so its pid hid who draws them.
    #[test]
    fn a_presented_element_belongs_to_the_process_that_draws_it() {
        let (own, launchd) = (std::process::id() as i32, 1);
        let element = Ax::presented(launchd, own).expect("macOS makes a presented element");
        assert_eq!(element.pid(), Some(own));
        assert_eq!(element.drawing_pid(), Some(launchd));
        assert_eq!(Drawer::of(own, &element).unwrap().pid, launchd);

        let plain = Ax::app(own).unwrap();
        assert_eq!(plain.drawing_pid(), Some(own));
    }

    #[test]
    fn a_hosted_part_covers_its_own_points_only() {
        let part = [100.0, 50.0, 200.0, 100.0];
        assert!(covers(part, (100.0, 50.0)));
        assert!(covers(part, (299.0, 149.0)));
        for outside in [(99.0, 60.0), (300.0, 60.0), (150.0, 49.0), (150.0, 150.0)] {
            assert!(!covers(part, outside), "{outside:?}");
        }
    }

    #[test]
    fn keys_for_a_helper_are_refused_like_its_mouse_events() {
        let pane = drawer("/S/Privacy.appex/Contents/MacOS/Privacy").unwrap();
        let refused = pane.refuse_keys((42, None)).unwrap_err();
        assert!(refused.to_string().contains("background keys"), "{refused}");
        let fault = refused.fault().unwrap();
        assert_eq!(fault.reason, Some("helper_process_surface"));
        assert_eq!(fault.target, (Some(42), None));
        let app = drawer("/Applications/A.app/Contents/MacOS/A").unwrap();
        assert!(app.refuse_keys((42, Some(7))).is_ok());
    }

    #[test]
    fn only_a_proven_helper_is_beyond_the_mouse() {
        for helper in [
            "/System/Library/ExtensionKit/Extensions/Privacy.appex/Contents/MacOS/Privacy",
            "/System/Library/Frameworks/AppKit.framework/Versions/C/XPCServices/\
             com.apple.appkit.xpc.openAndSavePanelService.xpc/Contents/MacOS/\
             com.apple.appkit.xpc.openAndSavePanelService",
            "/System/Library/Frameworks/LocalAuthentication.framework/Support/coreautha.bundle/\
             Contents/MacOS/coreautha",
            "/Applications/Notes.app/Contents/PlugIns/Share.appex/Contents/MacOS/Share",
        ] {
            let refused = drawer(helper).unwrap().refuse_mouse((APP, 7));
            assert!(refused.is_err(), "{helper}");
        }
        for app in [
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
            "/Applications/A.app/Contents/XPCServices/S.xpc/Contents/UI.app/Contents/MacOS/UI",
            "/usr/local/bin/tool",
            "",
        ] {
            let drawer = drawer(app).unwrap();
            assert!(drawer.takes_mouse(), "{app}");
            assert!(drawer.refuse_mouse((APP, 7)).is_ok(), "{app}");
        }
        // A page is another process's in every Safari click.
        let page = "/System/Library/Frameworks/WebKit.framework/Versions/A/XPCServices/\
                    com.apple.WebKit.WebContent.xpc/Contents/MacOS/com.apple.WebKit.WebContent";
        assert_eq!(drawer(page), None);
    }

    #[test]
    fn the_refusal_names_the_drawer_and_points_to_the_foreground() {
        let pane = drawer("/S/Privacy.appex/Contents/MacOS/Privacy").unwrap();
        let refused = Hit::drawn_by(Some(pane)).refuse_mouse((42, 7)).unwrap_err();
        let fault = refused.fault().unwrap();
        assert!(refused.is(RefusalCode::BackgroundUnavailable));
        assert!(refused.to_string().contains("Privacy draws"), "{refused}");
        assert_eq!(fault.reason, Some("helper_process_surface"));
        assert_eq!(fault.target, (Some(42), Some(7)));
        assert_eq!(fault.effect, Effect::Refused);
        assert_eq!(
            fault.escalation,
            Some(EscalationKind::RetryWithForegroundDelivery)
        );
        assert!(Hit::default().refuse_mouse((42, 7)).is_ok());
    }

    /// The app's pid passed the prompt check. Whatever draws the element must pass it too, whether
    /// or not it takes the mouse, and a prompt gets no foreground hint.
    #[test]
    fn a_prompt_in_another_apps_window_is_refused_as_a_prompt() {
        let _shown = PromptShown::start();
        let element = Ax::app(PROMPT_PID).unwrap();
        for beyond_mouse in [None, Some("coreautha".to_owned())] {
            let drawer = Drawer {
                pid: PROMPT_PID,
                beyond_mouse,
            };
            for prompt in [PromptInput::Refuse, PromptInput::Decline] {
                let refused = drawer.admit(prompt, &element).unwrap_err();
                assert!(refused.is(RefusalCode::SecurityPromptProtected));
                assert!(refused.fault().unwrap().escalation.is_none());
            }
            assert!(drawer.admit(PromptInput::Allow, &element).is_ok());
        }
    }
}
