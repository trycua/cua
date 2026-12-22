// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Terminal detection for Linux keyboard routes. A class hint can select
//! real key events, but direct PTY delivery requires an exact, unambiguous
//! X11 window and a unique terminal owned by the emulator.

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
/// terminal emulators. Kept in sync with the inline list in
/// `tools/impl_.rs::is_terminal_process` — this constant is the
/// canonical source.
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

#[cfg(target_os = "linux")]
pub(crate) use linux::is_terminal_process;

#[cfg(target_os = "linux")]
mod linux {
    use std::fs::{self, File};
    use std::io::Write;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    use crate::interaction::{Admitted, Prepared, WindowInputRoute};
    use crate::inventory;
    use cua_driver_core::action_record::{ActionTransport, RequestedDelivery};

    pub(crate) fn is_terminal_process(pid: u32) -> bool {
        let name = fs::read(format!("/proc/{pid}/cmdline"))
            .ok()
            .and_then(|cmd| {
                let first = cmd.split(|b| *b == 0).next()?;
                Some(
                    std::path::Path::new(std::str::from_utf8(first).ok()?)
                        .file_name()?
                        .to_str()?
                        .to_owned(),
                )
            })
            .or_else(|| fs::read_to_string(format!("/proc/{pid}/comm")).ok());
        name.is_some_and(|name| super::is_terminal_process_name(name.trim()))
    }

    /// `pidfd_open(2)` — a handle to `pid` usable with `pidfd_getfd`.
    fn pidfd_open(pid: u32) -> Option<OwnedFd> {
        // SAFETY: thin syscall wrapper; returns a fresh fd or -1 on error.
        let ret = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0) };
        (ret >= 0).then(|| unsafe { OwnedFd::from_raw_fd(ret as i32) })
    }

    /// `pidfd_getfd(2)` — duplicate `remote_fd` out of the target into our process.
    fn pidfd_getfd(pidfd: &OwnedFd, remote_fd: i32) -> Option<OwnedFd> {
        // SAFETY: thin syscall wrapper; returns a fresh fd or -1 on error.
        let ret = unsafe { libc::syscall(libc::SYS_pidfd_getfd, pidfd.as_raw_fd(), remote_fd, 0) };
        (ret >= 0).then(|| unsafe { OwnedFd::from_raw_fd(ret as i32) })
    }

    /// pts index of a pty *master* fd, or `None` if `fd` is not a master.
    fn pts_number(fd: i32) -> Option<u32> {
        let mut n: libc::c_uint = 0;
        // SAFETY: TIOCGPTN writes a c_uint through the pointer; it fails with
        // ENOTTY on anything that isn't a pty master, which we treat as "no match".
        let ret = unsafe { libc::ioctl(fd, libc::TIOCGPTN, &mut n as *mut libc::c_uint) };
        (ret == 0).then_some(n as u32)
    }

    fn only_terminal(numbers: impl IntoIterator<Item = u32>) -> Option<u32> {
        let mut numbers = numbers.into_iter();
        let first = numbers.next()?;
        numbers.all(|other| other == first).then_some(first)
    }

    /// Never infer the active pane or tab from PID or XID ordering.
    fn terminal_number(pid: u32) -> Option<u32> {
        only_terminal(
            crate::proc_fs::process_family(pid)
                .into_iter()
                .filter_map(|child| {
                    if child == pid {
                        return None;
                    }
                    let path = fs::read_link(format!("/proc/{child}/fd/0")).ok()?;
                    path.strip_prefix("/dev/pts").ok()?.to_str()?.parse().ok()
                }),
        )
    }

    fn sole_window(pid: u32, xid: u64) -> Option<inventory::WindowRecord> {
        let list = inventory::list(Some(pid)).ok()?;
        let [window] = list.windows.as_slice() else {
            return None;
        };
        (list.partial_reason.is_none()
            && window.exact()
            && window.info.pid == Some(pid)
            && window.key.id == xid
            && window.owner.is_some())
        .then(|| window.clone())
    }

    fn sole_master(pid: u32, number: u32) -> Option<File> {
        let pidfd = pidfd_open(pid)?;
        let mut master = None;
        for entry in fs::read_dir(format!("/proc/{pid}/fd")).ok()? {
            let entry = entry.ok()?;
            let path = fs::read_link(entry.path()).ok()?;
            if !matches!(path.to_str(), Some("/dev/ptmx" | "/dev/pts/ptmx")) {
                continue;
            }
            let remote = entry.file_name().to_str()?.parse::<i32>().ok()?;
            let local = pidfd_getfd(&pidfd, remote)?;
            if pts_number(local.as_raw_fd())? != number {
                return None;
            }
            // A dup shares status flags with the emulator. Never change them
            // or hold the cancellation lock across a blocking terminal write.
            // SAFETY: F_GETFL only reads flags of this borrowed descriptor.
            let flags = unsafe { libc::fcntl(local.as_raw_fd(), libc::F_GETFL) };
            if flags < 0 || flags & libc::O_NONBLOCK == 0 {
                return None;
            }
            master = Some(File::from(local));
        }
        master
    }

    fn dispatch(mut writer: impl Write, text: &str) -> anyhow::Result<()> {
        Prepared::new(ActionTransport::LinuxPty, || {
            let sent = crate::input::action::admit(|| writer.write(text.as_bytes()))??;
            anyhow::ensure!(
                sent == text.len(),
                "terminal accepted only part of the text"
            );
            Ok(())
        })
        .dispatch()?
        .finish_for(RequestedDelivery::Background)?;
        Ok(())
    }

    impl Admitted {
        /// Only a preparation miss can proceed to another keyboard route.
        pub(crate) fn terminal_input(self, pid: u32, xid: u64, text: &str) -> anyhow::Result<bool> {
            if self.route != WindowInputRoute::X11Background || !is_terminal_process(pid) {
                return Ok(false);
            }
            let Some(window) = sole_window(pid, xid) else {
                return Ok(false);
            };
            let Some(number) = terminal_number(pid) else {
                return Ok(false);
            };
            let Some(master) = sole_master(pid, number) else {
                return Ok(false);
            };
            anyhow::ensure!(
                sole_window(pid, xid)
                    .is_some_and(|live| live.key == window.key && live.owner == window.owner),
                "window_identity_stale: terminal owner or inventory changed"
            );
            dispatch(master, text)?;
            Ok(true)
        }
    }

    #[cfg(test)]
    #[test]
    fn a_terminal_requires_one_destination_and_one_non_replayed_send() {
        assert_eq!(only_terminal([]), None);
        assert_eq!(only_terminal([7, 7]), Some(7));
        assert_eq!(only_terminal([7, 7, 12]), None);
        let mut bytes = [0u8; 2];
        let error = dispatch(&mut bytes[..], "abc").unwrap_err();
        let unknown = error
            .downcast_ref::<crate::interaction::DeliveryUnknown>()
            .unwrap();
        assert_eq!(unknown.0, ActionTransport::LinuxPty);
        assert_eq!(&bytes, b"ab");
        let action = crate::input::action::Action::new(std::time::Duration::from_secs(5));
        action.abandon();
        let _bound = crate::input::action::bind(action);
        assert!(dispatch(&mut bytes[..], "xy").is_err());
        assert_eq!(&bytes, b"ab");
    }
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
    fn rejects_non_terminal_process_names() {
        for n in ["firefox", "code", "chrome", "nautilus", "gedit", ""] {
            assert!(
                !is_terminal_process_name(n),
                "non-terminal {n:?} must not match"
            );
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
