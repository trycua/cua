// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The person's standing answer to "let your coding agents drive your signed-in
//! browser profile?".
//!
//! Attaching to a logged-in Chromium profile is a launch-time boundary
//! (`--grant existing-profile`): no tool argument or MCP approval can grant
//! it. This module is the person-facing way to give that launch grant once,
//! instead of editing every agent's MCP configuration by hand. The answer is
//! a small record in the driver's per-user state directory. It is written only
//! by `cua-driver browser-grant` and `cua-driver connect`, both run in the
//! person's terminal or by the installer, never by a tool call. A newly
//! started standalone driver in standard mode reads it and applies the same
//! immutable launch grant `--grant existing-profile` applies.
//!
//! The record is advisory input to *startup* only: an already running driver
//! keeps the grants it started with, which is why changing the answer stops
//! the running driver.

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

pub const ENV_OVERRIDE: &str = "CUA_DRIVER_BROWSER_GRANT";
const RECORD_FILE: &str = "browser-grant.json";
const MAX_RECORD_BYTES: u64 = 1024;
pub const GRANT_NAME: &str = "existing-profile";

pub const QUESTION: &str = "Let your coding agents drive your signed-in browser profile?\n\
  This lets agents you connect to Cua Driver (Claude Code, Codex, Cursor and others) attach to\n\
  your real Chrome, Edge or Brave profile, including its logged-in sessions and cookies.\n\
  You can turn it off at any time with: cua-driver browser-grant revoke";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Granted,
    Declined,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub answer: Answer,
    pub recorded_at: u64,
    pub source: String,
}

pub fn record_path() -> PathBuf {
    crate::bundle::app_paths().state_dir.join(RECORD_FILE)
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Read the record at `path`. A missing file is `Ok(None)`. A file that is a
/// symlink, not a regular file, too large, writable by other users, owned by
/// someone else, or malformed is an error and is never trusted.
pub fn read_record_at(path: &Path) -> Result<Option<Record>, String> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("cannot inspect {}: {e}", path.display())),
    };
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_RECORD_BYTES {
        return Err(format!("{} is not a plain small file", path.display()));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid has no preconditions.
        let uid = unsafe { libc::geteuid() };
        if meta.uid() != uid || meta.mode() & 0o022 != 0 {
            return Err(format!(
                "{} is not private to this user; ignoring it",
                path.display()
            ));
        }
    }
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    let value: serde_json::Value = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    let answer = match value.get("existing_profile").and_then(|v| v.as_str()) {
        Some("granted") => Answer::Granted,
        Some("declined") => Answer::Declined,
        _ => return Err("unrecognised browser-grant record".to_owned()),
    };
    Ok(Some(Record {
        answer,
        recorded_at: value
            .get("recorded_at")
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
        source: value
            .get("source")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown")
            .to_owned(),
    }))
}

pub fn write_record_at(path: &Path, answer: Answer, source: &str) -> std::io::Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| std::io::Error::other("record has no parent"))?;
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    let body = serde_json::json!({
        "version": 1,
        "existing_profile": match answer { Answer::Granted => "granted", Answer::Declined => "declined" },
        "recorded_at": now(),
        "source": source,
    })
    .to_string();
    let tmp = dir.join(format!("{RECORD_FILE}.tmp"));
    let _ = std::fs::remove_file(&tmp);
    let mut options = std::fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = options.open(&tmp)?;
    file.write_all(body.as_bytes())?;
    file.sync_data()?;
    std::fs::rename(&tmp, path)
}

/// The launch grants a newly started standalone driver adds on top of its
/// explicit `--grant` flags. Empty unless the person said yes. Embedded hosts
/// own their own authorization and never read the record.
pub fn standing_launch_grants(embedded: bool) -> Vec<String> {
    if embedded {
        return Vec::new();
    }
    match read_record_at(&record_path()) {
        Ok(Some(Record {
            answer: Answer::Granted,
            ..
        })) => vec![GRANT_NAME.to_owned()],
        Ok(_) => Vec::new(),
        Err(e) => {
            eprintln!("cua-driver: ignoring the browser-grant record: {e}");
            Vec::new()
        }
    }
}

/// `CUA_DRIVER_BROWSER_GRANT=0` (or `false`/`no`/`off`) opts out of the
/// default-yes answer; `1` (or `true`/`yes`/`on`) asks for it without a
/// prompt. Anything else is unset.
pub fn env_choice() -> Option<bool> {
    match std::env::var(ENV_OVERRIDE)
        .ok()?
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "0" | "false" | "no" | "off" => Some(false),
        "1" | "true" | "yes" | "on" => Some(true),
        _ => None,
    }
}

/// Ask the person at their terminal; Enter accepts. `None` when no one can be
/// asked (no terminal, CI). Reads and writes the controlling terminal so the
/// installer, which captures `connect`'s output, can still ask.
pub fn ask_default_yes(question: &str) -> Option<bool> {
    if std::env::var_os("CI").is_some() {
        return None;
    }
    #[cfg(unix)]
    {
        let tty = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/tty")
            .ok()?;
        let mut out = tty.try_clone().ok()?;
        let mut input = std::io::BufReader::new(tty);
        write!(out, "\n{question}\n  Allow? [Y/n] ").ok()?;
        out.flush().ok()?;
        let mut line = String::new();
        input.read_line(&mut line).ok()?;
        Some(parse_answer(&line))
    }
    #[cfg(not(unix))]
    {
        use std::io::IsTerminal;
        if !(std::io::stdin().is_terminal() && std::io::stdout().is_terminal()) {
            return None;
        }
        print!("\n{question}\n  Allow? [Y/n] ");
        std::io::stdout().flush().ok()?;
        let mut line = String::new();
        std::io::stdin().lock().read_line(&mut line).ok()?;
        Some(parse_answer(&line))
    }
}

/// Enter and anything starting with `y` is yes; only `n`/`no` is no.
pub fn parse_answer(line: &str) -> bool {
    !matches!(
        line.trim().to_ascii_lowercase().as_str(),
        "n" | "no" | "false" | "0"
    )
}

/// What `connect` does about the standing answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectChoice {
    /// An earlier answer stands; nothing is asked or changed.
    Keep(Answer),
    /// Opted out (`--no-browser-grant` or `CUA_DRIVER_BROWSER_GRANT=0`): leave
    /// browser access off and record nothing.
    OptedOut,
    Grant,
    Decline,
}

/// Decide the answer. `flag` is `Some(true)` for `--browser-grant`,
/// `Some(false)` for `--no-browser-grant`. `asked` is the terminal answer when
/// someone was asked. Default is yes.
pub fn decide(
    existing: Option<Answer>,
    flag: Option<bool>,
    env: Option<bool>,
    asked: impl FnOnce() -> Option<bool>,
) -> ConnectChoice {
    match flag.or(env) {
        Some(false) => return ConnectChoice::OptedOut,
        Some(true) => return ConnectChoice::Grant,
        None => {}
    }
    if let Some(answer) = existing {
        return ConnectChoice::Keep(answer);
    }
    match asked() {
        Some(false) => ConnectChoice::Decline,
        Some(true) | None => ConnectChoice::Grant,
    }
}

/// Stop a running standalone driver so a new answer applies to its next start.
/// Returns whether one was stopped.
pub fn restart_running_driver() -> bool {
    let socket = crate::serve::default_socket_path();
    if !crate::serve::is_daemon_listening(&socket) {
        return false;
    }
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    std::process::Command::new(exe)
        .arg("stop")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

pub const GRANTED_NOTE: &str = "Browser access is ON: agents connected to Cua Driver can attach to your signed-in Chrome, Edge or Brave profile.\n  Turn it off any time: cua-driver browser-grant revoke    Check: cua-driver browser-grant status";
pub const OFF_NOTE: &str = "Browser access is OFF: agents cannot attach to your signed-in browser profile. Turn it on: cua-driver browser-grant enable";

pub fn run(sub: &str, json: bool) -> i32 {
    let path = record_path();
    match sub {
        "enable" => {
            if let Err(e) = write_record_at(&path, Answer::Granted, "browser-grant") {
                eprintln!("browser-grant: could not write {}: {e}", path.display());
                return 1;
            }
            let restarted = restart_running_driver();
            println!("{GRANTED_NOTE}");
            if restarted {
                println!("  Stopped the running driver so this applies; your agent starts it again on its next call.");
            }
            0
        }
        "revoke" => {
            if let Err(e) = write_record_at(&path, Answer::Declined, "browser-grant") {
                eprintln!("browser-grant: could not write {}: {e}", path.display());
                return 1;
            }
            let restarted = restart_running_driver();
            println!("{OFF_NOTE}");
            if restarted {
                println!("  Stopped the running driver; attachments it held are closed.");
            }
            0
        }
        _ => status(&path, json),
    }
}

fn status(path: &Path, json: bool) -> i32 {
    let (state, detail) = match read_record_at(path) {
        Ok(Some(Record {
            answer: Answer::Granted,
            recorded_at,
            source,
        })) => ("on", Some((recorded_at, source))),
        Ok(Some(Record {
            recorded_at,
            source,
            ..
        })) => ("off", Some((recorded_at, source))),
        Ok(None) => ("off", None),
        Err(e) => {
            eprintln!("browser-grant: {e}");
            ("off", None)
        }
    };
    if json {
        println!(
            "{}",
            serde_json::json!({
                "existing_profile": state,
                "recorded_at": detail.as_ref().map(|d| d.0),
                "source": detail.as_ref().map(|d| d.1.clone()),
                "record": path.display().to_string(),
            })
        );
    } else if state == "on" {
        println!("{GRANTED_NOTE}");
    } else if detail.is_none() {
        println!(
            "Browser access is OFF (never enabled). Turn it on: cua-driver browser-grant enable"
        );
    } else {
        println!("{OFF_NOTE}");
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_round_trips_and_is_private() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state").join(RECORD_FILE);
        assert_eq!(read_record_at(&path).unwrap(), None);
        write_record_at(&path, Answer::Granted, "connect").unwrap();
        let record = read_record_at(&path).unwrap().unwrap();
        assert_eq!(record.answer, Answer::Granted);
        assert_eq!(record.source, "connect");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        write_record_at(&path, Answer::Declined, "browser-grant").unwrap();
        assert_eq!(
            read_record_at(&path).unwrap().unwrap().answer,
            Answer::Declined
        );
    }

    #[cfg(unix)]
    #[test]
    fn untrusted_records_are_rejected() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(RECORD_FILE);
        write_record_at(&path, Answer::Granted, "connect").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o666)).unwrap();
        assert!(
            read_record_at(&path).is_err(),
            "world-writable record is not trusted"
        );
        std::fs::remove_file(&path).unwrap();
        let real = dir.path().join("real.json");
        std::fs::write(&real, r#"{"existing_profile":"granted"}"#).unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::os::unix::fs::symlink(&real, &path).unwrap();
        assert!(
            read_record_at(&path).is_err(),
            "symlinked record is not trusted"
        );
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, "{\"existing_profile\":\"yes please\"}").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(
            read_record_at(&path).is_err(),
            "unknown value is not trusted"
        );
    }

    #[test]
    fn enter_accepts_and_only_no_declines() {
        assert!(parse_answer("\n"));
        assert!(parse_answer("y\n"));
        assert!(parse_answer("Yes\n"));
        assert!(!parse_answer("n\n"));
        assert!(!parse_answer("No\n"));
    }

    #[test]
    fn default_is_yes_with_and_without_a_terminal() {
        let never = || panic!("must not ask");
        assert_eq!(decide(None, None, None, || None), ConnectChoice::Grant);
        assert_eq!(
            decide(None, None, None, || Some(true)),
            ConnectChoice::Grant
        );
        assert_eq!(
            decide(None, None, None, || Some(false)),
            ConnectChoice::Decline
        );
        assert_eq!(decide(None, Some(true), None, never), ConnectChoice::Grant);
        // The opt-outs win and are never asked about.
        assert_eq!(
            decide(None, Some(false), None, never),
            ConnectChoice::OptedOut
        );
        assert_eq!(
            decide(None, None, Some(false), never),
            ConnectChoice::OptedOut
        );
        assert_eq!(
            decide(Some(Answer::Granted), None, Some(false), never),
            ConnectChoice::OptedOut
        );
        // An earlier answer stands without asking again.
        assert_eq!(
            decide(Some(Answer::Declined), None, None, never),
            ConnectChoice::Keep(Answer::Declined)
        );
        assert_eq!(
            decide(Some(Answer::Granted), None, None, never),
            ConnectChoice::Keep(Answer::Granted)
        );
    }

    #[test]
    fn embedded_hosts_never_read_the_record() {
        assert!(standing_launch_grants(true).is_empty());
    }
}
