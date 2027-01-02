// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The parts of an app's window that another process draws: a System Settings pane is an app
//! extension, an Open or Save panel is an XPC service. A mouse event posted to the app's pid stops
//! in the app. The post succeeds and the control never sees it, so such a click is refused.

use crate::{
    ax::{
        bindings::{element_at_screen_position, Ax},
        exact_target::element_window_id,
    },
    security_prompt,
    windows::{executable_for_pid, front_window_at, OnScreenWindows},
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
        Self::among(pid, element.pid()?, executable_for_pid)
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
        let Some(name) = &self.beyond_mouse else {
            return Ok(());
        };
        Err(Refusal::background(format!(
            "{name} draws this part of the window, and background mouse events reach only the \
             app's own process"
        ))
        .reason("helper_process_surface")
        .target(pid as u32, u64::from(window)))
    }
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
        let Some(element) = element_at_screen_position(pid, x, y) else {
            return Ok(Self::default());
        };
        // The hit-test can return the element of a sibling window.
        let inside = unsafe { element_window_id(*element) }.is_some_and(|found| found.is(window));
        // Another process can name a window of its own. The app's front window at the point, which
        // the hit-test answered for, decides then.
        let drawer = Drawer::of(pid, &element).filter(|_| {
            inside || {
                windows.clear_if_stale_for_snapshot(desktop().snapshot());
                front_window_at(windows.get_or_capture(), pid, x, y) == Some(window)
            }
        });
        if let Some(drawer) = &drawer {
            drawer.admit(prompt, &element)?;
        }
        Ok(Self {
            element: inside.then_some(element),
            drawer,
        })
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
