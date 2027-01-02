// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Which session an unnamed command belongs to.
//!
//! `cua-driver apps select 42` and the `cua-driver computer` after it are two
//! processes that must meet in one session, and two terminals must not. The
//! terminal is the common ground: a command looks up its ancestors until one
//! has a controlling terminal, and is named after the oldest process on it.
//! Agents often run each command detached, so the terminal can belong to a
//! parent. With no terminal at all, the oldest process of this user is the app
//! everything was started from.

pub const SESSION_ENV: &str = "CUA_DRIVER_SESSION";

/// `--session`, else [`SESSION_ENV`], else this terminal. `Err` says what to
/// pass when nothing here tells this caller from another: a shared fallback
/// would let two agents act on each other's app.
pub fn session(given: Option<&str>) -> Result<String, String> {
    let named = |name: &str| (!name.trim().is_empty()).then(|| name.to_owned());
    given
        .map(str::to_owned)
        .or_else(|| std::env::var(SESSION_ENV).ok().as_deref().and_then(named))
        .or_else(os::terminal)
        .ok_or_else(|| {
            format!(
                "no terminal to name a session after. Pass --session <name> or set {SESSION_ENV}."
            )
        })
}

#[cfg(unix)]
struct Process {
    parent: u32,
    uid: u32,
    terminal: Option<u64>,
    /// With the PID, an identity the OS does not hand out twice.
    started: u64,
}

#[cfg(unix)]
fn name(own: u32, uid: u32, process: impl Fn(u32) -> Option<Process>) -> String {
    const DEEPEST: usize = 64;
    let mut pid = own;
    let mut on_terminal: Option<(u64, String)> = None;
    let mut oldest = format!("app-{own}");
    for _ in 0..DEEPEST {
        let Some(found) = process(pid).filter(|found| found.uid == uid) else {
            break;
        };
        let identity = format!("{pid}-{}", found.started);
        match (&on_terminal, found.terminal) {
            (None, None) => {}
            (None, Some(terminal)) => on_terminal = Some((terminal, identity.clone())),
            (Some((same, _)), Some(terminal)) if *same == terminal => {
                on_terminal = Some((terminal, identity.clone()));
            }
            (Some(_), _) => break,
        }
        oldest = format!("app-{identity}");
        if found.parent <= 1 {
            break;
        }
        pid = found.parent;
    }
    on_terminal.map_or(oldest, |(_, identity)| format!("tty-{identity}"))
}

#[cfg(unix)]
mod os {
    use super::Process;

    pub fn terminal() -> Option<String> {
        let uid = rustix::process::getuid().as_raw();
        Some(super::name(std::process::id(), uid, process))
    }

    #[cfg(target_os = "macos")]
    pub fn process(pid: u32) -> Option<Process> {
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
        let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::uninit();
        let read = unsafe {
            libc::proc_pidinfo(
                libc::c_int::try_from(pid).ok()?,
                libc::PROC_PIDTBSDINFO,
                0,
                info.as_mut_ptr().cast(),
                size,
            )
        };
        if read != size {
            return None;
        }
        let info = unsafe { info.assume_init() };
        Some(Process {
            parent: info.pbi_ppid,
            uid: info.pbi_ruid,
            terminal: (!matches!(info.e_tdev, 0 | u32::MAX)).then_some(info.e_tdev.into()),
            started: info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec,
        })
    }

    #[cfg(not(target_os = "macos"))]
    pub fn process(pid: u32) -> Option<Process> {
        use std::os::unix::fs::MetadataExt as _;
        let path = format!("/proc/{pid}");
        let uid = std::fs::metadata(&path).ok()?.uid();
        parse_stat(&std::fs::read_to_string(format!("{path}/stat")).ok()?, uid)
    }

    /// The command name is in parentheses and may hold anything, so count
    /// fields from the last one.
    #[cfg(any(not(target_os = "macos"), test))]
    pub fn parse_stat(stat: &str, uid: u32) -> Option<Process> {
        let fields: Vec<&str> = stat.rsplit_once(')')?.1.split_whitespace().collect();
        let field = |number: usize| fields.get(number - 3)?.parse::<i64>().ok();
        Some(Process {
            parent: field(4)?.try_into().ok()?,
            uid,
            terminal: Some(field(7)?).filter(|tty| *tty > 0).map(|tty| tty as u64),
            started: field(22)?.try_into().ok()?,
        })
    }
}

#[cfg(windows)]
mod os {
    /// Windows Terminal names each tab. Other consoles have a window.
    pub fn terminal() -> Option<String> {
        use windows::Win32::System::Console::GetConsoleWindow;
        if let Some(tab) = std::env::var("WT_SESSION")
            .ok()
            .filter(|tab| !tab.is_empty())
        {
            return Some(format!("tty-{tab}"));
        }
        let console = unsafe { GetConsoleWindow() };
        (!console.is_invalid()).then(|| format!("tty-{:x}", console.0 as usize))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// `(pid, parent, uid, terminal)`.
    fn named(own: u32, tree: &[(u32, u32, u32, Option<u64>)]) -> String {
        let tree: HashMap<_, _> = tree.iter().map(|row| (row.0, *row)).collect();
        name(own, 501, |pid| {
            let (_, parent, uid, terminal) = *tree.get(&pid)?;
            Some(Process {
                parent,
                uid,
                terminal,
                started: u64::from(pid) * 10,
            })
        })
    }

    #[test]
    fn commands_meet_at_their_terminal() {
        let tty = Some(7);
        let shell = [(100, 90, 501, tty), (90, 80, 0, tty), (80, 1, 501, None)];
        let with =
            |rows: &[(u32, u32, u32, Option<u64>)], own| named(own, &[rows, &shell].concat());
        // Two commands of one shell, one of them from a script.
        assert_eq!(with(&[(201, 100, 501, tty)], 201), "tty-100-1000");
        let script = [(301, 300, 501, tty), (300, 100, 501, tty)];
        assert_eq!(with(&script, 301), "tty-100-1000");
        // An agent in that shell that detaches what it runs.
        let detached = [(401, 400, 501, None), (400, 100, 501, tty)];
        assert_eq!(with(&detached, 401), "tty-100-1000");
        // A terminal inside it, such as a tmux pane, is its own.
        let pane = [(501, 500, 501, Some(8)), (500, 100, 501, None)];
        assert_eq!(with(&pane, 501), "tty-501-5010");
        // Nothing here has a terminal: the app that started it all.
        let app = [(601, 600, 501, None), (600, 1, 501, None)];
        assert_eq!(named(601, &app), "app-600-6000");
        assert_eq!(named(9, &[]), "app-9");
    }

    #[test]
    fn this_process_has_a_stable_valid_session() {
        let own = os::process(std::process::id()).expect("own process");
        assert_eq!(own.parent, std::os::unix::process::parent_id());
        assert!(own.started > 0);
        let name = os::terminal().expect("a name on every Unix");
        assert_eq!(Some(&name), os::terminal().as_ref());
        assert!(cua_driver_live::valid_name(&name), "{name}");
    }

    #[test]
    fn linux_process_rows_are_read_past_any_command_name() {
        let stat = "42 (a) b (c) S 7 42 42 34816 42 4194304 1 2 3 4 5 6 7 8 20 0 1 0 98765 1 2";
        let found = os::parse_stat(stat, 501).unwrap();
        assert_eq!((found.parent, found.terminal), (7, Some(34816)));
        assert_eq!(found.started, 98765);
        let detached = stat.replace("34816", "0");
        assert_eq!(os::parse_stat(&detached, 501).unwrap().terminal, None);
    }
}
