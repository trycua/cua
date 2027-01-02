// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Which session a `call` runs in, and `cua-driver sessions`.
//!
//! Each `call` is its own process, so the daemon can't tell which calls belong
//! together. The CLI says so by sending an ordinary session name.

use super::args::SessionsCommand;
use super::{exit, print_json, tools, usage};
use serde_json::{json, Value};

const SESSION_ENV: &str = "CUA_DRIVER_SESSION";

/// The daemon's label for an unnamed call.
const UNNAMED: &str = "default";

/// Name the session of a call: `--session`, else `session` in its arguments,
/// else the environment, else the terminal. Without any of them the daemon
/// gives the call a session that ends with it.
pub(super) fn apply(flag: Option<&str>, args: &mut Value) {
    apply_with(flag, args, terminal_session);
}

fn apply_with(flag: Option<&str>, args: &mut Value, terminal: impl FnOnce() -> Option<String>) {
    // The daemon refuses arguments that are not an object.
    let Some(fields) = args.as_object_mut() else {
        return;
    };
    let given = fields
        .get("session")
        .is_some_and(|session| !session.is_null() && session != "");
    if flag.is_none() && given {
        return;
    }
    match flag
        .map(str::to_owned)
        .or_else(|| ambient(terminal))
        .filter(|name| name != UNNAMED)
    {
        Some(name) => fields.insert("session".into(), json!(name)),
        None => fields.remove("session"),
    };
}

/// The name calls use when they give none.
fn ambient(terminal: impl FnOnce() -> Option<String>) -> Option<String> {
    crate::env_vars::var(SESSION_ENV)
        .filter(|name| !name.trim().is_empty())
        .or_else(terminal)
}

/// A name for the controlling terminal's session: the same for every command
/// in one terminal window, and never used again once its shell has exited.
///
/// Parent processes say nothing reliable about which calls belong together, so
/// a call without a terminal stays unnamed. So does every call on Windows: a
/// console has no session leader, its window handle is absent or a stand-in
/// under ConPTY, and no documented API names its host process.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn terminal_session() -> Option<String> {
    #[cfg(target_os = "linux")]
    use platform_linux::proc_fs::terminal_and_start;
    #[cfg(target_os = "macos")]
    use platform_macos::kinfo::terminal_and_start;

    let (device, _) = terminal_and_start(i32::try_from(std::process::id()).ok()?)?;
    // SAFETY: getsid takes no pointers. It is 0 for a leader in another pid
    // namespace, which cannot be identified from here.
    let leader = Some(unsafe { libc::getsid(0) }).filter(|pid| *pid > 0)?;
    let (leader_device, started) = terminal_and_start(leader)?;
    (leader_device == device).then(|| terminal_name(device, leader, started))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn terminal_session() -> Option<String> {
    None
}

/// Short enough for the agent cursor's badge, which shows it.
#[cfg(any(target_os = "macos", target_os = "linux", test))]
fn terminal_name(device: u32, leader: i32, started: u64) -> String {
    use sha2::{Digest as _, Sha256};
    let digest = Sha256::digest(format!("{device}:{leader}:{started}"));
    let id: String = digest[..6]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("terminal-{id}")
}

fn generated_name() -> String {
    let id = uuid::Uuid::new_v4().simple().to_string();
    format!("session-{}", &id[..12])
}

/// `cua-driver sessions`. Everything but the listing, which covers every
/// caller's sessions, is the lifecycle tool of the same name.
pub(super) fn run(socket_path: &str, json: bool, command: SessionsCommand) {
    let existing = |flag: Option<String>| {
        flag.or_else(|| ambient(terminal_session))
            .filter(|name| name != UNNAMED)
            .unwrap_or_else(|| {
                usage(format!(
                    "error: no session to use here. Pass --session <name> or set {SESSION_ENV}."
                ))
            })
    };
    let (tool, session) = match command {
        SessionsCommand::List => return crate::serve::run_sessions_list_cmd(socket_path, json),
        SessionsCommand::Start { session } => {
            ("start_session", session.unwrap_or_else(generated_name))
        }
        SessionsCommand::Get(arg) => ("get_session", existing(arg.session)),
        SessionsCommand::End(arg) => ("end_session", existing(arg.session)),
    };
    let result = tools::ask(socket_path, tool, &json!({ "session": session })).unwrap_or_default();
    if result["isError"] == true {
        let message = result["content"][0]["text"].as_str();
        eprintln!(
            "{session}: {}",
            message.unwrap_or("the daemon reported an error")
        );
        exit(1);
    }
    let state = &result["structuredContent"];
    if json {
        return print_json(state, false);
    }
    match tool {
        // Only the name, for `export CUA_DRIVER_SESSION="$(...)"`.
        "start_session" => println!("{session}"),
        "get_session" => println!(
            "{session}: {}, idle {}s, expires in {}s",
            state["state"].as_str().unwrap_or("unknown"),
            state["idle_seconds"],
            state["expires_in_seconds"]
        ),
        _ => println!("{session}: ended"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env_vars::Overrides;

    fn applied(flag: Option<&str>, mut args: Value, terminal: Option<&str>) -> Value {
        apply_with(flag, &mut args, || terminal.map(str::to_owned));
        args
    }

    #[test]
    fn a_session_comes_from_the_flag_then_the_json_then_the_environment_then_the_terminal() {
        let mut env = Overrides::new();
        env.set(SESSION_ENV, "env");
        let json = || json!({"pid": 1, "session": "json"});
        let none = || json!({"pid": 1});
        let named = |name: &str| json!({"pid": 1, "session": name});

        assert_eq!(applied(Some("flag"), json(), Some("tty")), named("flag"));
        assert_eq!(applied(None, json(), Some("tty")), named("json"));
        assert_eq!(applied(None, none(), Some("tty")), named("env"));
        for empty in ["", " "] {
            env.set(SESSION_ENV, empty);
            assert_eq!(applied(None, none(), Some("tty")), named("tty"));
        }
        env.unset(SESSION_ENV);
        assert_eq!(applied(None, none(), Some("tty")), named("tty"));
        assert_eq!(applied(None, none(), None), none());
        // An empty name in the JSON is no name.
        for empty in [json!(""), Value::Null] {
            let args = json!({"pid": 1, "session": empty});
            assert_eq!(applied(None, args.clone(), Some("tty")), named("tty"));
            assert_eq!(applied(None, args, None), none());
        }
    }

    /// Two unnamed calls at once must not meet in a session called `default`.
    #[test]
    fn default_keeps_a_call_unnamed() {
        let mut env = Overrides::new();
        env.unset(SESSION_ENV);
        assert_eq!(applied(Some("default"), json!({}), Some("tty")), json!({}));
        env.set(SESSION_ENV, "default");
        assert_eq!(applied(None, json!({}), Some("tty")), json!({}));
    }

    #[test]
    fn invalid_arguments_reach_the_daemon_unchanged() {
        for args in [json!([1]), Value::Null, json!("text")] {
            assert_eq!(applied(Some("flag"), args.clone(), None), args);
        }
        let args = json!({"session": 5});
        assert_eq!(applied(None, args.clone(), Some("tty")), args);
    }

    #[test]
    fn a_terminal_name_is_stable_short_and_specific() {
        let name = terminal_name(268435456, 4321, 1_767_225_600_000_000);
        assert_eq!(name, terminal_name(268435456, 4321, 1_767_225_600_000_000));
        assert!(name.starts_with("terminal-"));
        // Shown whole under the cursor and in `sessions --json`.
        assert_eq!(
            cursor_overlay::sanitize_session_label(&name).as_deref(),
            Some(name.as_str())
        );
        for other in [
            terminal_name(268435457, 4321, 1_767_225_600_000_000),
            terminal_name(268435456, 4322, 1_767_225_600_000_000),
            terminal_name(268435456, 4321, 1_767_225_600_000_001),
        ] {
            assert_ne!(name, other);
        }
        assert_ne!(generated_name(), generated_name());
    }
}
