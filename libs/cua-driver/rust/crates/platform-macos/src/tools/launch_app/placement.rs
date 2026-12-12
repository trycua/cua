// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Only windows created during this launch are eligible, including when
//! LaunchServices hands the request to an existing process.
use crate::{
    apps::nsworkspace::LaunchVisibility,
    virtual_display::{self, DisplayInfo},
    windows::{self, WindowInfo},
};
use cua_driver_contract::SetWindowFrameInput;
use std::{
    collections::HashSet,
    time::{Duration, Instant},
};

pub(super) fn display(id: u32) -> Option<DisplayInfo> {
    virtual_display::list()
        .into_iter()
        .find(|d| d.display_id == id && d.width > 0.0 && d.height > 0.0)
}

pub(super) struct Placement {
    id: u32,
    before: HashSet<u32>,
    pub(super) visibility: LaunchVisibility,
}

impl Placement {
    pub(super) fn prepare(
        id: u32,
        bundle: Option<&str>,
        new_instance: bool,
    ) -> anyhow::Result<Self> {
        // Never ask LaunchServices to hide a user's running application.
        let hides = new_instance
            || bundle.is_some_and(|bid| {
                crate::apps::nsworkspace::running_pids_for_bundle(bid).is_empty()
            });
        let windows = windows::all_windows_any_layer();
        anyhow::ensure!(!windows.is_empty(), "Cannot identify pre-existing windows");
        anyhow::ensure!(
            display(id).is_some(),
            "Agent display disappeared before launch"
        );
        Ok(Self {
            id,
            before: windows.into_iter().map(|w| w.window_id).collect(),
            visibility: if hides {
                LaunchVisibility::HiddenUntilPlaced
            } else {
                LaunchVisibility::PreserveExisting
            },
        })
    }

    fn candidates(&self, pid: i32, mut windows: Vec<WindowInfo>) -> Vec<WindowInfo> {
        windows.retain(|w| {
            w.pid == pid
                && !self.before.contains(&w.window_id)
                && w.bounds.width > 1.0
                && w.bounds.height > 1.0
        });
        windows
    }

    pub(super) fn finish(&self, pid: i32, budget: Duration) -> Result<Vec<WindowInfo>, String> {
        let deadline = Instant::now() + budget;
        // Keep observing through the launch guard, even after the first
        // document appears. AX can lag WindowServer during a cold start.
        loop {
            let target = display(self.id).ok_or("Agent display disappeared during launch")?;
            let new = self.candidates(pid, windows::launch_windows(pid, false));
            let mut failure = None;
            for window in &new {
                if let Some(input) = destination(window, &target) {
                    if let Err(error) = super::super::set_window_frame::place_launch_window(&input)
                    {
                        failure = Some(error);
                    }
                }
            }
            if Instant::now() >= deadline {
                if let Some(error) = failure {
                    return Err(error);
                }
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }

        let read_back = || {
            let target = display(self.id).ok_or("Agent display disappeared during launch")?;
            let mut new = self.candidates(pid, windows::launch_windows(pid, true));
            if new.is_empty() {
                return Err("No new application window was observed".to_owned());
            }
            if let Some(w) = new.iter().find(|w| destination(w, &target).is_some()) {
                return Err(format!(
                    "Window {} is outside the agent display",
                    w.window_id
                ));
            }
            super::rank_launch_windows(&mut new);
            Ok(new)
        };
        let placed = read_back()?;
        use objc2_app_kit::NSRunningApplication;
        unsafe {
            let app = NSRunningApplication::runningApplicationWithProcessIdentifier(pid)
                .ok_or("Launched application exited")?;
            if app.isHidden() {
                if self.visibility != LaunchVisibility::HiddenUntilPlaced {
                    return Err("The existing application is hidden. Use a new instance to avoid revealing its windows".into());
                }
                if !app.unhide() {
                    return Err("macOS refused to unhide the placed application".into());
                }
                return read_back();
            }
        }
        Ok(placed)
    }
}

fn destination(window: &WindowInfo, display: &DisplayInfo) -> Option<SetWindowFrameInput> {
    let b = &window.bounds;
    if b.x >= display.x
        && b.y >= display.y
        && b.x + b.width <= display.x + display.width
        && b.y + b.height <= display.y + display.height
    {
        return None;
    }
    let width = b.width.min(display.width);
    let height = b.height.min(display.height);
    Some(SetWindowFrameInput {
        pid: window.pid as u32,
        window_id: window.window_id.into(),
        x: display.x + ((display.width - width) / 2.0).floor(),
        y: display.y + ((display.height - height) / 2.0).floor(),
        width,
        height,
        session: None,
    })
}

#[cfg(test)]
mod tests {
    use super::super::tests::window;
    use super::*;

    #[test]
    fn only_new_windows_of_the_launched_pid_move_and_fit_the_display() {
        let placement = Placement {
            id: 9,
            before: HashSet::from([1]),
            visibility: LaunchVisibility::PreserveExisting,
        };
        let target = DisplayInfo {
            display_id: 9,
            x: -1280.0,
            y: -100.0,
            width: 1280.0,
            height: 800.0,
        };
        let mut unrelated = window(2, "Other", 400.0, 400.0);
        unrelated.pid = 43;
        let mut hidden = window(3, "New", 800.0, 600.0);
        hidden.is_on_screen = false;
        let mut new = placement.candidates(
            42,
            vec![
                window(1, "Existing", 600.0, 400.0),
                unrelated,
                hidden,
                window(4, "Large", 1920.0, 1080.0),
            ],
        );
        assert_eq!(new.len(), 2);
        let first = destination(&new[0], &target).unwrap();
        assert_eq!((first.pid, first.window_id), (42, 3));
        assert_eq!(
            (first.x, first.y, first.width, first.height),
            (-1040.0, 0.0, 800.0, 600.0)
        );
        let second = destination(&new[1], &target).unwrap();
        assert_eq!(second.window_id, 4);
        assert_eq!(
            (second.x, second.y, second.width, second.height),
            (-1280.0, -100.0, 1280.0, 800.0)
        );
        new[0].bounds.x = first.x;
        assert!(destination(&new[0], &target).is_none());
    }
}
