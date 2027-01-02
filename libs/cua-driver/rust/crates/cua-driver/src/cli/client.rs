// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The daemon handshake every daemon-backed command shares.

use super::exit;
use crate::serve::{send_request, DaemonRequest, DaemonResponse};
use cua_driver_core::daemon::DaemonClientKind;
use serde_json::Value;

/// One CLI-owned tool call, observed once by the daemon.
pub(super) fn tool_request(tool: &str, args: Value) -> DaemonRequest {
    DaemonRequest {
        name: Some(tool.to_owned()),
        client_kind: Some(DaemonClientKind::Cli),
        ..DaemonRequest::direct("call", Some(args))
    }
}

/// Why no command can be sent to `socket_path`, or `None` when a daemon that
/// speaks this CLI's contract serves it. One small exchange answers both.
fn daemon_problem(socket_path: &str, not_running: impl FnOnce() -> String) -> Option<String> {
    // Opening a pipe that has no instance retries for seconds, so look for
    // one first without consuming it.
    if cfg!(windows) && !crate::serve::is_daemon_listening(socket_path) {
        return Some(not_running());
    }
    let reply = send_request(socket_path, &DaemonRequest::metadata());
    if cfg!(not(windows)) && reply.is_err() {
        return Some(not_running());
    }
    cua_driver_sdk::check_daemon_metadata(
        socket_path,
        reply.and_then(DaemonResponse::into_metadata),
    )
    .err()
    .map(|error| format!("Cua Driver daemon on {socket_path} is incompatible: {error}"))
}

pub(super) fn require_daemon(socket_path: &str, not_running: impl FnOnce() -> String) {
    if let Some(problem) = daemon_problem(socket_path, not_running) {
        eprintln!("{problem}");
        exit(1);
    }
}

/// The command that starts a daemon on `socket_path` when a daemon-only
/// command finds none (#4802).
///
/// A command never starts one itself. On macOS the daemon must run as the Cua
/// Driver app through LaunchServices, so it uses the app's own Accessibility
/// and Screen Recording grants. A bare `serve` from a shell would run inside
/// the caller's process tree and use the caller's grants instead. An embedded
/// host runs its own daemon in its process tree, so it keeps `serve`.
pub(super) fn daemon_start_hint(socket_path: &str) -> String {
    let cli_name = crate::bundle::cli_name();
    let default_socket = socket_path == crate::serve::default_socket_path();
    let socket = shell_argument(socket_path);
    #[cfg(target_os = "macos")]
    if !cua_driver_core::embedded_mode() {
        return if default_socket {
            format!("Start it with: {cli_name} permissions grant")
        } else {
            // LaunchServices starts the app in `/`, so a relative path would
            // name a different socket than the one this command used.
            let absolute = std::path::absolute(socket_path)
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|_| socket_path.to_owned());
            let app = shell_argument(&crate::bundle::app_bundle_path());
            // `sockaddr_un.sun_path` holds 104 bytes on macOS, NUL included.
            const MAX_SOCKET_PATH: usize = 103;
            if absolute.len() > MAX_SOCKET_PATH {
                format!(
                    "{} is longer than the {MAX_SOCKET_PATH} bytes macOS allows for a socket path. \
                     Start it with: open -n -g {app} --args serve --socket <shorter absolute path>, \
                     then pass the same --socket here.",
                    shell_argument(&absolute)
                )
            } else {
                format!(
                    "Start it with: open -n -g {app} --args serve --socket {}",
                    shell_argument(&absolute)
                )
            }
        };
    }
    if default_socket {
        format!("Start it with: {cli_name} serve")
    } else {
        format!("Start it with: {cli_name} serve --socket {socket}")
    }
}

/// Quote `value` so a hint stays one argument when pasted into a POSIX
/// shell. Windows pipe names are printed as they are.
pub(super) fn shell_argument(value: &str) -> String {
    let plain = !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "/._-+:,@%=".contains(c));
    if plain || cfg!(target_os = "windows") {
        value.to_owned()
    } else {
        format!("'{}'", value.replace('\'', "'\\''"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #4802: a command does not start a daemon. Its hint names a start that
    /// keeps Cua Driver's own identity on macOS.
    #[test]
    fn daemon_start_hint_names_a_launch_that_keeps_the_app_identity() {
        #[cfg(unix)]
        {
            let hint = daemon_start_hint("/tmp/a b;$(x)'q.sock");
            assert!(
                hint.ends_with(r#"--socket '/tmp/a b;$(x)'\''q.sock'"#),
                "{hint}"
            );
        }
        let cli = crate::bundle::cli_name();
        let default_hint = daemon_start_hint(&crate::serve::default_socket_path());
        let custom_hint = daemon_start_hint("/tmp/cua-test.sock");
        #[cfg(target_os = "macos")]
        {
            assert_eq!(
                default_hint,
                format!("Start it with: {cli} permissions grant")
            );
            assert_eq!(
                custom_hint,
                format!(
                    "Start it with: open -n -g {} --args serve --socket /tmp/cua-test.sock",
                    crate::bundle::app_bundle_path()
                )
            );
            // Either form names the socket by its absolute path.
            let relative_hint = daemon_start_hint("rel/cua-test.sock");
            let expected = std::env::current_dir().unwrap().join("rel/cua-test.sock");
            assert!(
                relative_hint.contains(&shell_argument(&expected.to_string_lossy())),
                "{relative_hint}"
            );
            let long_hint = daemon_start_hint(&"s".repeat(100));
            assert!(
                long_hint.contains("longer than the 103 bytes")
                    && long_hint.contains("--socket <shorter absolute path>"),
                "{long_hint}"
            );
        }
        #[cfg(not(target_os = "macos"))]
        {
            assert_eq!(default_hint, format!("Start it with: {cli} serve"));
            assert_eq!(
                custom_hint,
                format!("Start it with: {cli} serve --socket /tmp/cua-test.sock")
            );
        }
    }
}

#[cfg(all(test, unix))]
mod daemon_compatibility_tests {
    use super::daemon_problem;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;

    #[test]
    fn incompatible_daemon_is_refused_before_a_cli_action_can_dispatch() {
        let mut metadata = cua_driver_core::daemon::current_daemon_metadata();
        metadata.contract_version = "incompatible-test-contract".into();
        let reply = serde_json::json!({"ok": true, "result": metadata}).to_string();
        let (path, server) = daemon_answering(vec![reply]);
        let error = daemon_problem(&path, || unreachable!("a daemon answered")).unwrap();
        assert!(
            error.starts_with(&format!(
                "Cua Driver daemon on {path} is incompatible: invalid daemon response: \
                 incompatible daemon: contract version incompatible-test-contract"
            )),
            "{error}"
        );
        assert_eq!(server.join().unwrap(), ["metadata"]);
    }

    /// Answer each connection in turn with one line, and return the methods asked.
    fn daemon_answering(replies: Vec<String>) -> (String, std::thread::JoinHandle<Vec<String>>) {
        let directory = cua_driver_testkit::socket_tempdir().unwrap();
        let socket = directory.path().join("driver.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let path = socket.to_str().unwrap().to_owned();
        let server = std::thread::spawn(move || {
            let _directory = directory;
            replies
                .into_iter()
                .map(|reply| {
                    let (mut stream, _) = listener.accept().unwrap();
                    let mut line = String::new();
                    BufReader::new(stream.try_clone().unwrap())
                        .read_line(&mut line)
                        .unwrap();
                    writeln!(stream, "{reply}").unwrap();
                    let request: serde_json::Value = serde_json::from_str(&line).unwrap();
                    request["method"].as_str().unwrap().to_owned()
                })
                .collect()
        });
        (path, server)
    }

    #[test]
    fn a_compatible_daemon_is_accepted_after_one_small_exchange() {
        let metadata = cua_driver_core::daemon::current_daemon_metadata();
        let reply = serde_json::json!({"ok": true, "result": metadata}).to_string();
        let (path, server) = daemon_answering(vec![reply]);
        assert_eq!(daemon_problem(&path, || "absent".into()), None);
        // Never `list`, which serializes every tool schema.
        assert_eq!(server.join().unwrap(), ["metadata"]);
    }

    #[test]
    fn a_missing_or_silent_daemon_reads_as_not_running() {
        let directory = cua_driver_testkit::socket_tempdir().unwrap();
        let nothing = directory.path().join("nothing.sock");
        assert_eq!(
            daemon_problem(nothing.to_str().unwrap(), || "absent".into()).as_deref(),
            Some("absent")
        );
        let (path, server) = daemon_answering(vec!["not a daemon".into()]);
        assert_eq!(
            daemon_problem(&path, || "absent".into()).as_deref(),
            Some("absent")
        );
        server.join().unwrap();
    }

    #[test]
    fn a_daemon_that_refuses_the_handshake_is_incompatible_not_missing() {
        let reply = r#"{"ok":false,"error":"unknown method","exit_code":64}"#;
        let (path, server) = daemon_answering(vec![reply.into()]);
        assert_eq!(
            daemon_problem(&path, || "absent".into()),
            Some(format!(
                "Cua Driver daemon on {path} is incompatible: daemon transport error on {path}: \
                 daemon metadata request failed: unknown method"
            ))
        );
        server.join().unwrap();
    }
}
