// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `list-tools`, `describe`, `dump-docs` and `call`, and the daemon
//! handshake every daemon-backed command shares.

use super::{exit, print_json, Argv};
use crate::serve::{send_request, DaemonRequest, DaemonResponse};
use cua_driver_core::daemon::DaemonClientKind;
use serde_json::{json, Value};

fn registered(tools_list: &Value) -> Vec<&Value> {
    let tools = tools_list["tools"].as_array();
    let mut tools: Vec<_> = tools.into_iter().flatten().collect();
    tools.sort_by_key(|tool| tool["name"].as_str());
    tools
}

/// Print every tool as `name: first sentence`, by name.
pub fn list(tools_list: &Value) {
    for tool in registered(tools_list) {
        let Some(name) = tool["name"].as_str() else {
            continue;
        };
        let summary = first_sentence(tool["description"].as_str().unwrap_or(""));
        if summary.is_empty() {
            println!("{name}");
        } else {
            println!("{name}: {summary}");
        }
    }
}

/// Print a tool's full description and JSON input schema.
pub fn describe(tools_list: &Value, name: &str) {
    let tools = registered(tools_list);
    let Some(tool) = tools.iter().find(|tool| tool["name"] == name) else {
        eprintln!("Unknown tool: {name}");
        eprintln!("Available tools:");
        for name in tools.iter().filter_map(|tool| tool["name"].as_str()) {
            eprintln!("  {name}");
        }
        exit(64);
    };
    println!("name: {name}");
    let description = tool["description"].as_str().unwrap_or("");
    if !description.is_empty() {
        println!(
            "\ndescription:\n{}",
            description.strip_suffix('\n').unwrap_or(description)
        );
    }
    println!("\ninput_schema:");
    print_json(&input_schema(tool), true);
}

fn input_schema(tool: &Value) -> Value {
    tool.get("inputSchema")
        .cloned()
        .unwrap_or_else(|| json!({"type": "object"}))
}

/// Print the machine-readable docs: `cli`, `mcp`, or both under those keys.
pub fn dump_docs(tools_list: &Value, pretty: bool, kind: &str) {
    let tools = tools_list["tools"].as_array().into_iter().flatten();
    let tools = tools.map(|tool| {
        let hint = |name: &str| {
            tool["annotations"]
                .get(name)
                .cloned()
                .unwrap_or(json!(false))
        };
        json!({
            "name": tool["name"],
            "description": tool.get("description").cloned().unwrap_or(json!("")),
            "input_schema": input_schema(tool),
            "read_only": hint("readOnlyHint"),
            "destructive": hint("destructiveHint"),
            "idempotent": hint("idempotentHint"),
        })
    });
    let mcp = json!({
        "version": env!("CARGO_PKG_VERSION"),
        "tools": tools.collect::<Value>(),
    });
    let cli = super::surface::docs();
    let docs = match kind {
        "cli" => cli,
        "mcp" => mcp,
        _ => json!({ "cli": cli, "mcp": mcp }),
    };
    print_json(&docs, pretty);
}

/// One CLI-owned tool call, observed once by the daemon.
pub(super) fn tool_request(tool: &str, args: Value) -> DaemonRequest {
    DaemonRequest {
        name: Some(tool.to_owned()),
        client_kind: Some(DaemonClientKind::Cli),
        ..DaemonRequest::direct("call", Some(args))
    }
}

/// A tool's JSON arguments, from the positional word or else piped stdin. A
/// word that is not JSON exits instead of falling back to stdin, which would
/// surface later as a misleading missing-field error.
pub(super) fn json_argument(word: Option<&str>, command: &str, piped: &str) -> Option<Value> {
    let Some(word) = word else {
        return read_stdin_json();
    };
    match serde_json::from_str(word) {
        Ok(value) => Some(value),
        Err(error) => {
            eprintln!(
                "error: positional JSON arg to 'cua-driver {command}' did not parse: {error}
       received: {word}

hint: PowerShell 5.1 strips quotes around JSON field names in
      multi-field args. Pipe the JSON via stdin instead:
        '{{\"pid\":1234,\"window_id\":5678}}' | cua-driver {piped}

      Or use PowerShell 7+ (pwsh) which preserves the quotes."
            );
            exit(2);
        }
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
/// `call` never starts one itself. On macOS the daemon must run as the Cua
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

/// Compatibility with a daemon from before session negotiation.
fn legacy_call(socket_path: &str, tool: &str, args: Value) -> anyhow::Result<DaemonResponse> {
    let named = args["session"]
        .as_str()
        .is_some_and(|session| !session.is_empty() && session != "default");
    // Calls that name a public session share one daemon-scoped namespace. Any
    // other call owns a disposable transport session, closed right after it.
    let session_id = if named {
        "cli-explicit".to_owned()
    } else {
        format!("cli-{}", uuid::Uuid::new_v4())
    };
    let request = DaemonRequest {
        session_id: Some(session_id.clone()),
        ..tool_request(tool, args)
    };
    let response = send_request(socket_path, &request);
    if !named {
        let cleanup = DaemonRequest {
            session_id: Some(session_id),
            client_kind: Some(DaemonClientKind::Cli),
            ..DaemonRequest::new("session_end")
        };
        if let Err(error) = send_request(socket_path, &cleanup) {
            eprintln!("warning: disposable session cleanup failed: {error}");
        }
    }
    response
}

/// Invoke a tool through the running daemon: result on stdout, errors on
/// stderr. Calls never bypass the daemon, so policy, session state and
/// platform identity keep one enforcement point.
pub fn call(argv: &Argv, tool: &str, json_args: Option<Value>) {
    let socket_path = argv.socket_or_default();
    require_daemon(&socket_path, || {
        format!(
            "Cua Driver daemon is not running on {socket_path}. \
             `call` does not start it automatically.\n{}",
            daemon_start_hint(&socket_path)
        )
    });

    let mut args = json_args.unwrap_or_else(|| json!({}));
    cua_driver_core::tool_args::sanitize_reserved_args(&mut args);
    let response = match crate::proxy::stream::cli_call(&socket_path, tool, &args) {
        Ok(None) => legacy_call(&socket_path, tool, args),
        Ok(Some(response)) => Ok(response),
        Err(error) => Err(error),
    };
    let response = response.unwrap_or_else(|error| {
        eprintln!("Cua Driver daemon request on {socket_path} failed: {error}");
        exit(1);
    });
    if !response.ok {
        if let Some(error) = response.error {
            eprintln!("{error}");
        }
        exit(response.exit_code.unwrap_or(1));
    }
    let Some(result) = response.result else {
        return;
    };

    let mut image = None;
    for item in result["content"].as_array().into_iter().flatten() {
        let Some(data) = item["data"].as_str().filter(|_| item["type"] == "image") else {
            continue;
        };
        match argv.value("--screenshot-out-file") {
            Some(path) => write_screenshot(&path, data),
            None => image = Some((data, item["mimeType"].as_str().unwrap_or("image/png"))),
        }
    }
    if let Some(out) = render_call_stdout(&result, image, argv.has("--text")) {
        println!("{out}");
    }
    if result["isError"] == true {
        exit(1);
    }
}

fn write_screenshot(path: &str, base64: &str) {
    use base64::Engine as _;
    match base64::engine::general_purpose::STANDARD.decode(base64) {
        Ok(bytes) => {
            if let Err(error) = std::fs::write(path, bytes) {
                eprintln!("--screenshot-out-file: failed to write {path}: {error}");
            }
        }
        Err(error) => eprintln!("--screenshot-out-file: base64 decode failed: {error}"),
    }
}

/// What `call` prints for one tool result: `structuredContent` as JSON with
/// any `(base64, mime)` image merged in, because for most tools the text only
/// restates it. `text_only` prefers the text blocks.
fn render_call_stdout(
    result: &Value,
    image: Option<(&str, &str)>,
    text_only: bool,
) -> Option<String> {
    let content = result["content"].as_array().into_iter().flatten();
    let text: Vec<&str> = content
        .filter(|item| item["type"] == "text")
        .filter_map(|item| item["text"].as_str())
        .collect();
    let structured = result.get("structuredContent");
    if structured.is_none() || (text_only && !text.is_empty()) {
        return (!text.is_empty()).then(|| text.join("\n"));
    }
    let mut structured = structured?.clone();
    if let (Some((data, mime)), Some(fields)) = (image, structured.as_object_mut()) {
        fields.insert("screenshot_png_b64".into(), json!(data));
        fields.insert("screenshot_mime_type".into(), json!(mime));
    }
    Some(format!("{structured:#}"))
}

/// Read JSON from stdin when stdin is a pipe (non-interactive). Returns `None`
/// when stdin is a terminal or the input isn't valid JSON.
/// Matches Swift's "If omitted, reads from stdin when stdin is a pipe."
///
/// Strips a leading UTF-8 BOM (`U+FEFF`, bytes `EF BB BF`) before parsing.
/// Without this, payloads written via PowerShell 5.1's
/// `Set-Content -Encoding utf8` (which silently prepends a BOM) parse as
/// invalid JSON and the call falls through to default-args, producing
/// confusing "Missing required integer field" errors despite the caller
/// having sent a valid-looking payload. See the 2026-05-23 dogfood journal.
fn read_stdin_json() -> Option<serde_json::Value> {
    use std::io::{self, IsTerminal, Read};
    let stdin = io::stdin();
    if stdin.is_terminal() {
        return None;
    }
    let mut buf = String::new();
    stdin.lock().read_to_string(&mut buf).ok()?;
    let trimmed = buf.trim();
    // U+FEFF is one character (3 bytes UTF-8) — `str::strip_prefix` matches by
    // chars, so a single `'\u{feff}'` is the right comparand.
    let stripped = trimmed.strip_prefix('\u{feff}').unwrap_or(trimmed);
    serde_json::from_str(stripped).ok()
}

fn first_sentence(text: &str) -> String {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let flat: String = trimmed
        .split("\n\n")
        .next()
        .unwrap_or(trimmed)
        .split('\n')
        .collect::<Vec<_>>()
        .join(" ");
    let mut sentence = String::new();
    let mut prev = ' ';
    for ch in flat.chars() {
        if (prev == '.' || prev == '?' || prev == '!') && ch == ' ' {
            break;
        }
        sentence.push(ch);
        prev = ch;
    }
    let mut s = sentence.trim().to_string();
    if s.ends_with('.') {
        s.pop();
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A result whose text says more than its structured content.
    fn prose_result() -> serde_json::Value {
        serde_json::json!({
            "content": [{"type": "text", "text": "# Drag\nPress, move, release."}],
            "structuredContent": {"topic": "drag", "platform": "macOS"}
        })
    }

    #[test]
    fn call_output_defaults_to_structured_json_and_leaves_text_out() {
        let out = render_call_stdout(&prose_result(), None, false).unwrap();
        let printed: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(printed["topic"], "drag");
        assert!(!out.contains("Press, move, release."));
    }

    #[test]
    fn call_text_flag_prints_the_text_blocks_instead_of_structured_json() {
        let out = render_call_stdout(&prose_result(), None, true).unwrap();
        assert_eq!(out, "# Drag\nPress, move, release.");
    }

    #[test]
    fn call_text_flag_joins_several_text_blocks_and_skips_other_content() {
        let result = serde_json::json!({
            "content": [
                {"type": "text", "text": "first"},
                {"type": "image", "data": "AAAA", "mimeType": "image/png"},
                {"type": "text", "text": "second"}
            ],
            "structuredContent": {"ok": true}
        });
        let out = render_call_stdout(&result, None, true).unwrap();
        assert_eq!(out, "first\nsecond");
    }

    #[test]
    fn call_text_flag_falls_back_to_structured_json_when_there_is_no_text() {
        let result = serde_json::json!({"structuredContent": {"x": 1, "y": 2}});
        let out = render_call_stdout(&result, None, true).unwrap();
        let printed: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(printed, serde_json::json!({"x": 1, "y": 2}));
    }

    #[test]
    fn call_output_without_structured_content_prints_the_text() {
        let result = serde_json::json!({
            "content": [{"type": "text", "text": "one"}, {"type": "text", "text": "two"}]
        });
        assert_eq!(
            render_call_stdout(&result, None, false).unwrap(),
            "one\ntwo"
        );
    }

    #[test]
    fn call_output_with_nothing_printable_prints_nothing() {
        let result = serde_json::json!({"content": []});
        assert!(render_call_stdout(&result, None, false).is_none());
        assert!(render_call_stdout(&result, None, true).is_none());
    }

    #[test]
    fn call_output_still_merges_the_image_into_structured_json() {
        let result = serde_json::json!({"structuredContent": {"snapshot_id": "s1"}});
        let image = Some(("QUJD", "image/png"));
        let out = render_call_stdout(&result, image, false).unwrap();
        let printed: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(printed["snapshot_id"], "s1");
        assert_eq!(printed["screenshot_png_b64"], "QUJD");
        assert_eq!(printed["screenshot_mime_type"], "image/png");
    }

    /// #4802: `call` does not start a daemon. Its hint names a start that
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
        let directory = cua_driver_testkit::socket_tempdir().unwrap();
        let socket = directory.path().join("driver.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut request_line = String::new();
            BufReader::new(stream.try_clone().unwrap())
                .read_line(&mut request_line)
                .unwrap();
            let request: serde_json::Value = serde_json::from_str(&request_line).unwrap();
            assert_eq!(request["method"], "metadata");

            let mut metadata = cua_driver_core::daemon::current_daemon_metadata();
            metadata.contract_version = "incompatible-test-contract".into();
            let mut writer = stream;
            writeln!(
                writer,
                "{}",
                serde_json::json!({"ok": true, "result": metadata})
            )
            .unwrap();
        });

        let path = socket.to_str().unwrap();
        let error = daemon_problem(path, || unreachable!("a daemon answered")).unwrap();
        assert!(
            error.starts_with(&format!(
                "Cua Driver daemon on {path} is incompatible: invalid daemon response: \
                 incompatible daemon: contract version incompatible-test-contract"
            )),
            "{error}"
        );
        server.join().unwrap();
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
