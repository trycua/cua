// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Which windows a launch opened when the process it started need not own
//! them: a wrapper script runs the real program, a splash screen comes first,
//! and a D-Bus activation goes to a process that already runs.

use crate::os_backend::{Pid, WindowId, WindowRecord};
use std::collections::HashSet;

pub struct LaunchSearch<'a> {
    pub launcher: u32,
    /// What the app is called: the launched command, and its desktop entry.
    pub names: &'a [String],
    /// The windows from before the launch.
    pub before: &'a HashSet<WindowId>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LaunchOwner {
    pub pid: u32,
    pub windows: Vec<WindowRecord>,
}

/// The windows of a launch among `all`: those of the launcher, else the new
/// ones of a process it forked, else the new ones of an app with its name.
/// `None` while there are none.
pub fn owner_of_launch(
    search: &LaunchSearch<'_>,
    all: &[WindowRecord],
    is_splash: impl Fn(WindowId) -> bool,
    forked: impl Fn(u32) -> bool,
) -> Option<LaunchOwner> {
    let owned = |pid: u32, new_only: bool| LaunchOwner {
        pid,
        windows: all
            .iter()
            .filter(|w| w.pid == Some(Pid(pid)) && !is_splash(w.id))
            .filter(|w| !new_only || !search.before.contains(&w.id))
            .cloned()
            .collect(),
    };
    let own = owned(search.launcher, false);
    if !own.windows.is_empty() {
        return Some(own);
    }
    let new = || {
        all.iter()
            .filter(|w| !search.before.contains(&w.id) && !is_splash(w.id))
            .filter_map(|w| Some((w.pid?.0, w)))
    };
    let named = |app: &str| search.names.iter().any(|name| is_app(app, name));
    let child = new().map(|(pid, _)| pid).find(|pid| forked(*pid));
    let pid = child.or_else(|| new().find(|(_, w)| named(&w.app)).map(|(pid, _)| pid))?;
    let mut owner = owned(pid, true);
    if child.is_none() {
        owner.windows.retain(|window| named(&window.app));
    }
    Some(owner)
}

/// Whether a window of class or app id `class` is of the app `command` names.
fn is_app(class: &str, command: &str) -> bool {
    let (class, command) = (class.to_ascii_lowercase(), command.to_ascii_lowercase());
    let program = program(&command);
    if class.is_empty() || program.is_empty() {
        return false;
    }
    let last = |name: &str, by| name.rsplit(by).next().unwrap_or_default().to_owned();
    let stem = last(program, '/');
    let stem = stem.trim_end_matches(".desktop");
    let (name, class_name) = (last(stem, '.'), last(&class, '.'));
    class == stem || class.contains(&name) || name.contains(&class_name)
}

/// The word of a command line that names the app: the program, past an
/// `env NAME=value` prefix (snap's `Exec=` lines), or the app id of a
/// `flatpak run` line.
fn program(command: &str) -> &str {
    let mut words = command
        .split_whitespace()
        .skip_while(|word| *word == "env" || word.contains('='));
    let program = words.next().unwrap_or_default();
    if program.rsplit('/').next() == Some("flatpak") && words.next() == Some("run") {
        if let Some(app_id) = words.find(|word| !word.starts_with('-')) {
            return app_id;
        }
    }
    program
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{accessibility::Frame, os_backend::WindowDetail};

    #[test]
    fn launched_commands_name_the_app_of_a_window() {
        for (class, command) in [
            ("org.gnome.Nautilus", "nautilus"),
            ("org.gnome.Nautilus", "nautilus --new-window"),
            ("Org.gnome.Nautilus", "org.gnome.Nautilus.desktop"),
            ("Gnome-terminal", "gnome-terminal"),
            ("libreoffice-calc", "libreoffice --calc /tmp/x.ods"),
            ("Evince", "evince /tmp/a.pdf"),
            ("Gedit", "/usr/bin/gedit --new-window"),
            (
                "firefox",
                "env BAMF_DESKTOP_FILE_HINT=/var/lib/firefox_firefox.desktop /snap/bin/firefox",
            ),
            (
                "gimp",
                "/usr/bin/flatpak run --branch=stable --command=gimp-2.10 org.gimp.GIMP",
            ),
        ] {
            assert!(is_app(class, command), "{class}: {command}");
        }
        for (class, command) in [
            ("Gedit", "nautilus"),
            ("Gedit", "evince /tmp/gedit"),
            ("", "nautilus"),
            ("Gedit", ""),
        ] {
            assert!(!is_app(class, command), "{class}: {command}");
        }
    }

    fn window(id: u64, pid: u32, app: &str) -> WindowRecord {
        WindowRecord {
            id: WindowId(id),
            pid: Some(Pid(pid)),
            app: app.into(),
            title: "t".into(),
            frame: Frame::Pixels(0, 0, 1, 1),
            on_screen: true,
            z_index: None,
            native: WindowDetail::Linux,
        }
    }

    #[test]
    fn a_launch_is_the_launcher_then_its_child_then_a_new_window_of_that_name() {
        let splash = window(10, 377, "libreoffice");
        let calc = window(20, 398, "libreoffice-calc");
        let other = window(30, 512, "localc");
        let owner = |all: &[WindowRecord], name: &str, before: &[u64], child: u32| {
            let search = LaunchSearch {
                launcher: 377,
                names: &[name.to_owned()],
                before: &before.iter().copied().map(WindowId).collect(),
            };
            let forked = |pid| pid == child;
            owner_of_launch(&search, all, |id| id == WindowId(10), forked)
                .map(|owner| (owner.pid, owner.windows.len()))
        };
        // A splash screen is not the app.
        assert_eq!(
            owner(std::slice::from_ref(&splash), "libreoffice", &[], 0),
            None
        );
        let all = [other, splash, calc];
        assert_eq!(owner(&all, "libreoffice", &[], 0), Some((398, 1)));
        assert_eq!(owner(&all, "localc", &[], 0), Some((512, 1)));
        assert_eq!(owner(&all, "localc", &[], 398), Some((398, 1)));
        // What was open before the launch is not its window.
        assert_eq!(owner(&all, "localc", &[30], 0), None);
        let own = [window(40, 377, "gimp")];
        assert_eq!(owner(&own, "gimp", &[40], 0), Some((377, 1)));
    }
}
