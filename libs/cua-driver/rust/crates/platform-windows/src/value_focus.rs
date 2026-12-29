// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Pure foreground-shield and post-write focus decisions for Windows `set_value`.

/// Whether a UIA value write needs the `EnableWindow` foreground-steal shield.
///
/// Background writes always keep it. A foreground write skips it when the
/// target window is already in front, because disabling a foreground top-level
/// window deactivates it before post-write focus runs. When a foreground write
/// targets a window behind another, the shield stays on until `engine::act`
/// acquires the foreground guard (so the prior window is preserved on a
/// borrowed foreground loan, and a failed write does not steal focus).
pub(crate) fn should_shield_value_write(foreground: bool, target_is_foreground: bool) -> bool {
    !foreground || !target_is_foreground
}

/// Focus decision for a control after a direct foreground value write.
///
/// - If the element already has keyboard focus, return `Ok(())` without reading
///   `IsKeyboardFocusable` or issuing a second `SetFocus` (a repeated `SetFocus`
///   in Chromium/CEF can collapse transient UI).
/// - If `IsKeyboardFocusable` is explicitly `false`, return `Err(not_focusable())`
///   without calling `SetFocus` or waiting.
/// - Otherwise (`Some(true)` or unreadable `None`), run `focus`.
pub(crate) fn decide_post_write_focus<E>(
    has_focus: Option<bool>,
    is_focusable: impl FnOnce() -> Option<bool>,
    not_focusable: impl FnOnce() -> E,
    focus: impl FnOnce() -> Result<(), E>,
) -> Result<(), E> {
    if has_focus == Some(true) {
        return Ok(());
    }
    if is_focusable() == Some(false) {
        return Err(not_focusable());
    }
    focus()
}

/// Whether a foreground UIA `ValuePattern` write should watch for an app
/// reload after focus. Restricted to reload-prone windows (File Explorer's
/// `CabinetWClass`) that are not Chromium and do not already hold focus, so
/// ordinary controls pay neither the focus query nor the settle wait.
pub(crate) fn should_watch_value_reload(
    foreground: bool,
    is_chromium: bool,
    is_reload_prone_window: impl FnOnce() -> bool,
    has_focus: impl FnOnce() -> Option<bool>,
) -> bool {
    foreground && !is_chromium && is_reload_prone_window() && has_focus() != Some(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn shield_is_skipped_only_when_foreground_write_targets_front_window() {
        assert!(should_shield_value_write(false, false));
        assert!(should_shield_value_write(false, true));
        assert!(should_shield_value_write(true, false));
        assert!(!should_shield_value_write(true, true));
    }

    #[test]
    fn already_focused_element_is_left_alone() {
        let result = decide_post_write_focus::<&str>(
            Some(true),
            || panic!("must not query focusability when already focused"),
            || panic!("must not refuse when already focused"),
            || panic!("must not call SetFocus when already focused"),
        );
        assert_eq!(result, Ok(()));
    }

    #[test]
    fn non_focusable_element_skips_set_focus() {
        for has_focus in [Some(false), None] {
            let result = decide_post_write_focus(
                has_focus,
                || Some(false),
                || "not keyboard-focusable",
                || panic!("must not call SetFocus on a non-focusable element"),
            );
            assert_eq!(result, Err("not keyboard-focusable"), "{has_focus:?}");
        }
    }

    #[test]
    fn focusable_or_unknown_element_delegates_and_propagates_errors() {
        for has_focus in [Some(false), None] {
            for is_focusable in [Some(true), None] {
                for outcome in [Ok(()), Err("UIA SetFocus unsupported")] {
                    let called = Cell::new(0);
                    let result = decide_post_write_focus(
                        has_focus,
                        || is_focusable,
                        || panic!("must not treat focusable/unknown as non-focusable"),
                        || {
                            called.set(called.get() + 1);
                            outcome
                        },
                    );
                    assert_eq!(called.get(), 1, "{has_focus:?} {is_focusable:?}");
                    assert_eq!(result, outcome, "{has_focus:?} {is_focusable:?}");
                }
            }
        }
    }

    #[test]
    fn reload_watch_is_restricted_to_unfocused_foreground_reload_prone_controls() {
        assert!(!should_watch_value_reload(
            false,
            false,
            || panic!("background write must not probe window class"),
            || panic!("background write must not probe focus"),
        ));
        assert!(!should_watch_value_reload(
            true,
            true,
            || panic!("Chromium write must not probe window class"),
            || panic!("Chromium write must not probe focus"),
        ));
        assert!(!should_watch_value_reload(
            true,
            false,
            || false,
            || panic!("ordinary window must not probe focus"),
        ));
        assert!(!should_watch_value_reload(
            true,
            false,
            || true,
            || Some(true),
        ));
        assert!(should_watch_value_reload(
            true,
            false,
            || true,
            || Some(false),
        ));
        assert!(should_watch_value_reload(true, false, || true, || None));
    }
}
