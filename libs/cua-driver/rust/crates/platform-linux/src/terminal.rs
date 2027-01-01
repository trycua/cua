// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Terminal-emulator detection for the Linux `type_text` path.
//!
//! Linux already routes terminal typing through pty injection
//! (`crate::tty::inject_terminal_input`), but that detection is
//! gated on a process-name match. Terminals like Ghostty don't always
//! resolve to a clean `process_name` (the binary is reported as
//! `ghostty` but the WM_CLASS may be the user-facing name), and the
//! WM_CLASS-based fallback below covers the gap.
//!
//! WM_CLASS substrings here are matched case-insensitively against
//! both the instance and class fields of `WM_CLASS`. Adding a new
//! terminal: append a substring to [`TERMINAL_WM_CLASS_SUBSTRINGS`]
//! and to [`TERMINAL_PROCESS_NAMES`] if the binary name is known.

/// Substrings that, when found in a window's `WM_CLASS` instance or
/// class field (case-insensitive), identify a terminal emulator.
///
/// Used by [`is_terminal_window`] to back up the per-pid
/// `is_terminal_process` check — handy when the terminal's binary
/// name doesn't appear in the limited list but its WM_CLASS does.
pub const TERMINAL_WM_CLASS_SUBSTRINGS: &[&str] = &[
    "alacritty",
    "ghostty",
    "gnome-terminal",
    "iterm",
    "kitty",
    "konsole",
    "terminal", // catches "Terminal", "xfce4-terminal-window", etc.
    "tilix",
    "wezterm",
    "xterm",
];

/// Process names (as returned by `process_name(pid)`) for known
/// terminal emulators.
pub const TERMINAL_PROCESS_NAMES: &[&str] = &[
    "alacritty",
    "ghostty",
    "gnome-terminal-server",
    "kitty",
    "konsole",
    "tilix",
    "wezterm-gui",
    "xfce4-terminal",
    "xterm",
];

/// Returns `true` if `process_name` is a known terminal emulator
/// binary name.
pub fn is_terminal_process_name(process_name: &str) -> bool {
    TERMINAL_PROCESS_NAMES.contains(&process_name)
}

/// The pty behind the terminal window `xid`: the ptys and the windows of one
/// emulator pair up in the order they were opened. `ptys` names the pty of
/// every process below the emulator, oldest process first, so each program a
/// shell runs repeats its shell's. `None` unless every window has exactly one
/// pty: with tabs or splits nothing says which one the window shows, and a
/// guess would type into another shell.
pub(crate) fn window_pty(windows: &[u64], xid: u64, ptys: &[u32]) -> Option<u32> {
    let mut windows = windows.to_vec();
    windows.sort_unstable();
    let mut opened: Vec<u32> = Vec::new();
    for pty in ptys {
        if !opened.contains(pty) {
            opened.push(*pty);
        }
    }
    let at = windows.iter().position(|window| *window == xid)?;
    (opened.len() == windows.len()).then(|| opened[at])
}

/// What a terminal writes to its pty when `text` is typed: one carriage return
/// for each Enter, however the caller spells the line break. A shell reads
/// that as a line feed. A program in raw mode reads the key itself, where a
/// line feed is Ctrl+J and `"\r\n"` is two keys.
pub(crate) fn pty_input(text: &str) -> String {
    text.replace("\r\n", "\r").replace('\n', "\r")
}

/// Returns `true` if either the instance or class field of `WM_CLASS`
/// contains (case-insensitively) one of the known terminal-emulator
/// substrings.
pub fn wm_class_matches_terminal(instance: &str, class: &str) -> bool {
    let i = instance.to_ascii_lowercase();
    let c = class.to_ascii_lowercase();
    TERMINAL_WM_CLASS_SUBSTRINGS
        .iter()
        .any(|s| i.contains(s) || c.contains(s))
}

/// Returns `true` if the window with X11 id `xid` belongs to a
/// terminal emulator, based on its `WM_CLASS` property. On native
/// Wayland the dispatcher folds the foreign-toplevel `app_id` into
/// both fields so the substring match still works for terminals like
/// Ghostty / kitty / alacritty. Returns `false` when no connection is
/// available or the property is unset.
#[cfg(target_os = "linux")]
pub fn is_terminal_window(xid: u64) -> bool {
    match crate::wayland::wm_class_dispatch(xid) {
        Some((instance, class)) => wm_class_matches_terminal(&instance, &class),
        None => false,
    }
}

/// Non-Linux build: the WM_CLASS-based detector is a no-op (there are
/// no X11 windows). Lets the function be referenced unconditionally
/// without per-call `#[cfg]` guards at the call site.
#[cfg(not(target_os = "linux"))]
pub fn is_terminal_window(_xid: u64) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_terminal_process_names_match() {
        // Literal names, not the helper's own table: Ghostty was the report's
        // primary regression.
        for n in ["ghostty", "alacritty", "kitty", "konsole", "xterm"] {
            assert!(
                is_terminal_process_name(n),
                "terminal process {n:?} must match"
            );
        }
    }

    #[test]
    fn a_window_keeps_its_own_pty_while_shells_run_programs() {
        // Shells on ptys 4 and 7; the first one runs an editor and its helper.
        let ptys = [4, 7, 4, 4];
        assert_eq!(window_pty(&[0x20, 0x10], 0x10, &ptys), Some(4));
        assert_eq!(window_pty(&[0x20, 0x10], 0x20, &ptys), Some(7));
        // The editor can also be older than the second window's shell.
        assert_eq!(window_pty(&[0x10, 0x20], 0x20, &[4, 4, 7]), Some(7));
    }

    #[test]
    fn a_window_with_tabs_or_an_unknown_window_has_no_certain_pty() {
        assert_eq!(window_pty(&[0x10], 0x10, &[4, 7]), None);
        assert_eq!(window_pty(&[0x10, 0x20], 0x10, &[4]), None);
        assert_eq!(window_pty(&[0x10], 0x30, &[4]), None);
        assert_eq!(window_pty(&[], 0x10, &[]), None);
    }

    #[test]
    fn rejects_non_terminal_process_names() {
        for n in ["firefox", "code", "chrome", "nautilus", "gedit", ""] {
            assert!(
                !is_terminal_process_name(n),
                "non-terminal {n:?} must not match"
            );
        }
    }

    #[test]
    fn every_line_break_reaches_the_pty_as_one_enter_key() {
        for (text, sent) in [
            // `press_key` Enter.
            ("\n", "\r"),
            ("ls -la\n", "ls -la\r"),
            ("dir\r\n", "dir\r"),
            ("y\r", "y\r"),
            ("a\n\nb\r\n\r\nc\r\r", "a\r\rb\r\rc\r\r"),
            // Nothing else changes.
            ("caf\u{e9}\t\u{65e5}\u{672c}", "caf\u{e9}\t\u{65e5}\u{672c}"),
            ("", ""),
        ] {
            assert_eq!(pty_input(text), sent, "{text:?}");
        }
    }

    #[test]
    fn wm_class_matches_documented_terminals() {
        // Real-world WM_CLASS pairs observed across distros.
        for (instance, class) in [
            ("alacritty", "Alacritty"),
            ("kitty", "kitty"),
            ("ghostty", "Ghostty"),
            ("Ghostty", ""),
            ("", "ghostty"),
            ("Konsole", "konsole"),
            ("gnome-terminal-server", "Gnome-terminal"),
            ("xterm", "XTerm"),
            ("tilix", "Tilix"),
            ("iterm", "iTerm"), // hypothetical port, but the substring matters
        ] {
            assert!(
                wm_class_matches_terminal(instance, class),
                "WM_CLASS=({instance:?}, {class:?}) must match a terminal"
            );
        }
    }

    #[test]
    fn wm_class_rejects_browsers_and_editors() {
        for (instance, class) in [
            ("firefox", "Firefox"),
            ("code", "Code"),
            ("chrome", "Google-chrome"),
            ("nautilus", "Org.gnome.Nautilus"),
            ("gedit", "Gedit"),
            ("", ""),
        ] {
            assert!(
                !wm_class_matches_terminal(instance, class),
                "WM_CLASS=({instance:?}, {class:?}) must not match a terminal"
            );
        }
    }
}
