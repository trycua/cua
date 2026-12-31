// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Whether a filtered display capture may show the menu bar.
//!
//! WindowServer draws the menu bar, so excluding an app from a capture does
//! not remove the app's menus from it. Since macOS 26, Control Center draws
//! the status items of every app too. The menu bar is therefore left out
//! unless each app that could draw in it is known and allowed.

use super::displays;
use crate::{
    apps,
    ax::bindings::{attr_is_absent, Ax},
    input::skylight,
};
use cua_driver_core::CaptureFilter;
use objc2_app_kit::{NSApplicationActivationPolicy, NSRunningApplication};

/// Bounds the one read of an excluded app that does not answer.
const STATUS_ITEM_TIMEOUT: f32 = 0.1;

/// The app whose menus are in the menu bar.
struct Owner {
    pid: i32,
    identifiers: Vec<String>,
}

/// Take a frame with the menu bar if it is allowed, and take it again without
/// if that is no longer so once the pixels are there.
pub(super) fn capture<T>(
    allowed: impl Fn() -> bool,
    mut take: impl FnMut(bool) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let show = allowed();
    let shot = take(show)?;
    if show && !allowed() {
        drop(shot);
        return take(false);
    }
    Ok(shot)
}

/// Whether `policy` asks for the menu bar of `display` and nothing in it can
/// belong to an excluded app. `excluded` are the running ones.
pub(super) fn allowed(policy: &CaptureFilter, display: u32, excluded: &[i32]) -> bool {
    policy.include_menu_bar && verified(policy, excluded, owner(display), has_no_status_item)
}

fn verified(
    policy: &CaptureFilter,
    excluded: &[i32],
    owner: Option<Owner>,
    has_no_status_item: impl Fn(i32) -> bool,
) -> bool {
    owner.is_some_and(|owner| {
        let names = owner.identifiers.iter().map(String::as_str);
        !excluded.contains(&owner.pid) && !policy.excludes(u32::try_from(owner.pid).ok(), names)
    }) && excluded.iter().all(|&pid| has_no_status_item(pid))
}

/// `None` where the owner is not certain.
fn owner(display: u32) -> Option<Owner> {
    let main = displays::main_id();
    let uuid = crate::os::frame::parking::uuid(display);
    if !is_active(
        &skylight::active_menu_bar_display()?,
        display == main,
        uuid.as_deref(),
    ) {
        return None;
    }
    let pid = apps::frontmost_pid_fresh().filter(|&pid| pid > 0)?;
    // An accessory app in front leaves the menus of the app before it.
    let app = unsafe { NSRunningApplication::runningApplicationWithProcessIdentifier(pid) }?;
    if unsafe { app.activationPolicy() } != NSApplicationActivationPolicy::Regular {
        return None;
    }
    let mut identifiers = apps::bundle_names_for_pid(pid);
    identifiers.extend(apps::bundle_id_for_pid(pid));
    (apps::frontmost_pid_fresh() == Some(pid)).then_some(Owner { pid, identifiers })
}

/// Whether the display has the active menu bar. With separate Spaces, every
/// other display keeps showing the menus of the app last used there.
fn is_active(active: &str, main: bool, uuid: Option<&str>) -> bool {
    if active == "Main" {
        return main;
    }
    uuid.is_some_and(|uuid| uuid.eq_ignore_ascii_case(active))
}

/// Without the Accessibility permission this can't be told, so it is `false`.
fn has_no_status_item(pid: i32) -> bool {
    Ax::app_within(pid, STATUS_ITEM_TIMEOUT)
        // SAFETY: the element is retained by its guard through the read.
        .is_some_and(|app| unsafe { attr_is_absent(*app, "AXExtrasMenuBar") })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    fn owner_of(pid: i32, id: &str) -> Option<Owner> {
        Some(Owner {
            pid,
            identifiers: vec![id.into()],
        })
    }

    #[test]
    fn an_excluded_or_unknown_owner_hides_the_menu_bar() {
        let policy = CaptureFilter {
            exclude_bundle_ids: vec!["com.example.vault".into()],
            exclude_pids: vec![7],
            include_menu_bar: true,
            ..Default::default()
        };
        let shows = |owner| verified(&policy, &[7, 8], owner, |_| true);
        assert!(shows(owner_of(3, "com.example.editor")));
        assert!(!shows(owner_of(7, "com.example.editor")), "excluded PID");
        assert!(
            !shows(owner_of(8, "com.example.editor")),
            "listed as excluded"
        );
        assert!(!shows(owner_of(9, "com.example.vault")), "excluded bundle");
        assert!(
            !shows(owner_of(9, "com.example.vault.helper")),
            "excluded helper"
        );
        assert!(!shows(None), "unknown owner");
        let unnamed = Owner {
            pid: 3,
            identifiers: vec![],
        };
        assert!(!shows(Some(unnamed)), "unverifiable identity");
    }

    #[test]
    fn an_excluded_status_item_hides_the_menu_bar() {
        let policy = CaptureFilter {
            exclude_pids: vec![7, 8],
            include_menu_bar: true,
            ..Default::default()
        };
        let shows = |with_item: i32| {
            verified(&policy, &[7, 8], owner_of(3, "editor"), |pid| {
                pid != with_item
            })
        };
        assert!(shows(0));
        assert!(!shows(7));
        assert!(!shows(8));
    }

    #[test]
    fn the_menu_bar_is_never_shown_unasked() {
        let policy = CaptureFilter {
            exclude_pids: vec![7],
            ..Default::default()
        };
        assert!(!allowed(&policy, displays::main_id(), &[]));
    }

    #[test]
    fn only_the_active_menu_bar_belongs_to_the_frontmost_app() {
        assert!(is_active("Main", true, None));
        assert!(!is_active("Main", false, Some("AB-1")));
        assert!(is_active("AB-1", false, Some("ab-1")));
        assert!(!is_active("AB-1", true, Some("AB-2")));
        assert!(!is_active("AB-1", true, None));
    }

    /// The menu bar setting of every frame taken, and the frame given out.
    fn frames(answers: &[bool]) -> (Vec<bool>, bool) {
        let asked = Cell::new(0);
        let taken = RefCell::new(Vec::new());
        let given = capture(
            || {
                asked.set(asked.get() + 1);
                answers[asked.get() - 1]
            },
            |show| {
                taken.borrow_mut().push(show);
                Ok(show)
            },
        )
        .unwrap();
        (taken.into_inner(), given)
    }

    #[test]
    fn a_menu_bar_that_changed_hands_is_never_given_out() {
        assert_eq!(frames(&[false]), (vec![false], false));
        assert_eq!(frames(&[true, true]), (vec![true], true));
        assert_eq!(frames(&[true, false]), (vec![true, false], false));
    }
}
