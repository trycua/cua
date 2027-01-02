// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `list-tools`, `describe`, `dump-docs` and `call`, and the daemon
//! handshake every daemon-backed command shares.

use super::args::CallArgs;
use super::{exit, print_json, session};
use crate::serve::{send_request, DaemonRequest, DaemonResponse};
use cua_driver_core::daemon::DaemonClientKind;
use serde_json::{json, Value};

fn registered(tools_list: &Value) -> Vec<&Value> {
    let tools = tools_list["tools"].as_array();
    let mut tools: Vec<_> = tools.into_iter().flatten().collect();
    tools.sort_by_key(|tool| tool["name"].as_str());
    tools
}

pub(super) fn is_registered(tools_list: &Value, name: &str) -> bool {
    registered(tools_list)
        .iter()
        .any(|tool| tool["name"] == name)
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

/// `dump-docs --type mcp`.
pub(super) fn docs(tools_list: &Value) -> Value {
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
    json!({
        "version": env!("CARGO_PKG_VERSION"),
        "tools": tools.collect::<Value>(),
    })
}

/// One CLI-owned tool call, observed once by the daemon.
pub(super) fn tool_request(tool: &str, args: Value) -> DaemonRequest {
    DaemonRequest {
        name: Some(tool.to_owned()),
        client_kind: Some(DaemonClientKind::Cli),
        ..DaemonRequest::direct("call", Some(args))
    }
}

/// A tool's JSON arguments, from the positional word or else piped stdin.
/// Input that is not JSON exits: the call would otherwise run without the
/// arguments the caller gave.
fn json_argument(word: Option<&str>, tool: &str) -> Option<Value> {
    let Some(word) = word else {
        return read_stdin_json().unwrap_or_else(|error| {
            eprintln!(
                "error: the JSON arguments on stdin for 'cua-driver call {tool}' could not be \
                 read, so the tool was not run: {error}"
            );
            exit(2);
        });
    };
    match serde_json::from_str(word) {
        Ok(value) => Some(value),
        Err(error) => {
            eprintln!(
                "error: positional JSON arg to 'cua-driver call' did not parse: {error}
       received: {word}

hint: PowerShell 5.1 strips quotes around JSON field names in
      multi-field args. Pipe the JSON via stdin instead:
        '{{\"pid\":1234,\"window_id\":5678}}' | cua-driver call {tool}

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

/// Run one tool through the daemon on `socket_path`. Exits when no daemon
/// answers or it rejects the call; a tool's own error is a result. Calls never
/// bypass the daemon, so policy, session state and platform identity keep one
/// enforcement point.
pub(super) fn ask(socket_path: &str, tool: &str, args: &Value) -> Option<Value> {
    require_daemon(socket_path, || {
        format!(
            "Cua Driver daemon is not running on {socket_path}. \
             `call` does not start it automatically.\n{}",
            daemon_start_hint(socket_path)
        )
    });
    let response = cua_driver_live::cli_call(socket_path, tool, args).unwrap_or_else(|error| {
        eprintln!("Cua Driver daemon request on {socket_path} failed: {error}");
        exit(1);
    });
    if !response.ok {
        if let Some(error) = response.error {
            eprintln!("{error}");
        }
        exit(response.exit_code.unwrap_or(1));
    }
    response.result
}

/// Invoke a tool: result on stdout, errors on stderr.
pub fn call(call: CallArgs) {
    let tool = call.tool.as_str();
    let mut args = json_argument(call.json.as_deref(), tool).unwrap_or_else(|| json!({}));
    cua_driver_core::tool_args::sanitize_reserved_args(&mut args);
    session::apply(call.session.session.as_deref(), &mut args);
    let Some(result) = ask(&call.socket.path(), tool, &args) else {
        return;
    };

    let image = first_image(&result);
    let out_file = call.screenshot_out_file.as_deref();
    let unsaved = out_file.and_then(|path| save_screenshot(path, image).err());
    let inline = image.filter(|_| out_file.is_none());
    if let Some(out) = render_call_stdout(&result, inline, call.text) {
        println!("{out}");
    }
    let failed = result["isError"] == true;
    // A failed tool already says why it has no image.
    let unsaved = unsaved.filter(|_| !failed || image.is_some());
    if let Some(reason) = &unsaved {
        // The caller must not mistake this for a tool that did not run.
        eprintln!(
            "--screenshot-out-file: '{tool}' ran, but its screenshot was not saved: {reason}"
        );
    }
    if failed || unsaved.is_some() {
        exit(1);
    }
}

/// The `(base64, mime)` of the first image block in a tool result.
fn first_image(result: &Value) -> Option<(&str, &str)> {
    let mut content = result["content"].as_array()?.iter();
    content.find_map(|item| {
        let data = item["data"].as_str().filter(|_| item["type"] == "image")?;
        Some((data, item["mimeType"].as_str().unwrap_or("image/png")))
    })
}

/// Write `image` to `path`, or say why the file does not hold it.
fn save_screenshot(path: &std::path::Path, image: Option<(&str, &str)>) -> Result<(), String> {
    use base64::Engine as _;
    let (data, _) = image.ok_or("the result has no image")?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_err(|error| format!("the image is not valid base64: {error}"))?;
    std::fs::write(path, bytes)
        .map_err(|error| format!("could not write {}: {error}", path.display()))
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

/// The JSON piped on stdin. `None` when stdin is a terminal or holds nothing,
/// which both mean a call without arguments.
fn read_stdin_json() -> Result<Option<Value>, String> {
    use std::io::{self, IsTerminal, Read};
    let stdin = io::stdin();
    if stdin.is_terminal() {
        return Ok(None);
    }
    let mut input = Vec::new();
    stdin
        .lock()
        .read_to_end(&mut input)
        .map_err(|error| error.to_string())?;
    let text = std::str::from_utf8(&input).map_err(|_| "it is not UTF-8 text".to_owned())?;
    // PowerShell 5.1's `Set-Content -Encoding utf8` prepends a byte order mark.
    let text = text.trim();
    let text = text.strip_prefix('\u{feff}').unwrap_or(text).trim();
    if text.is_empty() {
        return Ok(None);
    }
    serde_json::from_str(text)
        .map(Some)
        .map_err(|error| error.to_string())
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

    #[test]
    fn call_prints_structured_json_unless_text_is_asked_for() {
        use serde_json::{json, Value};
        let text = |text: &str| json!({"type": "text", "text": text});
        let image = json!({"type": "image", "data": "AAAA", "mimeType": "image/png"});
        let both = json!({
            "content": [text("first"), image, text("second")],
            "structuredContent": {"topic": "drag"},
        });
        let text_only = json!({"content": [text("one"), text("two")]});
        let json_only = json!({"structuredContent": {"x": 1}});
        let print = |result: &Value, as_text| render_call_stdout(result, None, as_text);
        let printed = |out: Option<String>| serde_json::from_str::<Value>(&out.unwrap()).unwrap();

        assert_eq!(printed(print(&both, false)), json!({"topic": "drag"}));
        assert_eq!(print(&both, true).unwrap(), "first\nsecond");
        assert_eq!(print(&text_only, false).unwrap(), "one\ntwo");
        assert_eq!(printed(print(&json_only, true)), json!({"x": 1}));
        for as_text in [false, true] {
            assert!(print(&json!({"content": []}), as_text).is_none());
        }

        let with_image = render_call_stdout(&json_only, Some(("QUJD", "image/png")), false);
        assert_eq!(
            printed(with_image),
            json!({"x": 1, "screenshot_png_b64": "QUJD", "screenshot_mime_type": "image/png"})
        );
    }

    #[test]
    fn a_screenshot_is_saved_or_the_reason_it_was_not_is_returned() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("shot.png");
        let image = |data: &str| json!({"type": "image", "data": data, "mimeType": "image/png"});
        let text = json!({"type": "text", "text": "done"});
        let save = |path: &std::path::Path, content: Value| {
            save_screenshot(path, first_image(&json!({ "content": content })))
        };

        // The option is documented to write the first image.
        save(&path, json!([text, image("Zmlyc3Q="), image("c2Vjb25k")])).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"first");

        let missing = directory.path().join("missing").join("shot.png");
        let error = save(&missing, json!([image("Zmlyc3Q=")])).unwrap_err();
        assert!(error.contains("could not write"), "{error}");
        assert!(error.contains("shot.png"), "{error}");

        let error = save(&path, json!([image("not base64!")])).unwrap_err();
        assert!(error.contains("not valid base64"), "{error}");
        let error = save(&path, json!([text])).unwrap_err();
        assert_eq!(error, "the result has no image");
        // A failed save leaves the earlier file as it was.
        assert_eq!(std::fs::read(&path).unwrap(), b"first");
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
