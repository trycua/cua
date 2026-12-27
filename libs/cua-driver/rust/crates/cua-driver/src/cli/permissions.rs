// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `cua-driver permissions status|grant`: the macOS grants Cua Driver runs
//! with, and the guided flow that raises their prompts.

use super::{exit, print_json, tools};
use serde_json::{json, Value};

#[derive(Debug, PartialEq)]
enum StatusAnswer {
    /// The platform's own text, when it has no macOS grants to report.
    Text(Vec<String>),
    Grants(Value),
    Unavailable,
}

/// Ask the daemon on `socket`, or else `read_app`. An explicit socket never
/// falls back: the installed app cannot answer for a custom or embedded
/// daemon. Returns whether a daemon was listening, and the answer.
fn query_status(
    socket: Option<&str>,
    json: bool,
    is_listening: impl FnOnce(&str) -> bool,
    send: impl FnOnce(
        &str,
        &crate::serve::DaemonRequest,
    ) -> anyhow::Result<crate::serve::DaemonResponse>,
    read_app: impl FnOnce() -> Option<Value>,
) -> (bool, StatusAnswer) {
    let socket_path = socket.map_or_else(crate::serve::default_socket_path, str::to_owned);
    let daemon_running = is_listening(&socket_path);
    let mut grants = None;
    if daemon_running {
        let request = tools::tool_request("check_permissions", json!({ "prompt": false }));
        let response = send(&socket_path, &request).ok();
        if let Some(result) = response.filter(|r| r.ok).and_then(|r| r.result) {
            if !json && result["structuredContent"].get("accessibility").is_none() {
                if let Some(content) = result["content"].as_array() {
                    let lines = content.iter().filter_map(|item| item["text"].as_str());
                    let lines = lines.map(str::to_owned).collect();
                    return (true, StatusAnswer::Text(lines));
                }
            }
            grants = daemon_permission_status(&result, json);
        }
    }
    if socket.is_none() {
        grants = grants.or_else(read_app);
    }
    let answer = match grants {
        Some(grants) => StatusAnswer::Grants(grants),
        None => StatusAnswer::Unavailable,
    };
    (daemon_running, answer)
}

/// Report the Accessibility and Screen Recording status Cua Driver runs
/// with — reliably, or not at all.
///
/// macOS attributes these permissions to the *responsible process*. When
/// the background service is running, we ask it: its answer is the one its
/// tool calls get, and its `source` names whose grants they are (Cua
/// Driver's own, or the app that started it). When it isn't, we start the
/// app briefly in the background (LaunchServices, so it is its own
/// responsible process) to read the status, then it exits. We never fall back to an in-process check: that
/// would report the *calling terminal's* grants and could print "on" while Cua
/// Driver itself has none. If no reliable answer is possible we say so and
/// give exactly one next step. Never raises a prompt.
pub(super) fn status(json: bool, socket: Option<&str>) {
    let cli_name = crate::bundle::cli_name();
    #[cfg(target_os = "macos")]
    let read_app = read_permissions_via_launchservices;
    #[cfg(not(target_os = "macos"))]
    let read_app = || None;
    let (daemon_running, answer) = query_status(
        socket,
        json,
        crate::serve::is_daemon_listening,
        crate::serve::send_request,
        read_app,
    );

    match answer {
        StatusAnswer::Text(lines) => lines.iter().for_each(|line| println!("{line}")),
        StatusAnswer::Grants(mut status) if json => {
            if let Some(fields) = status.as_object_mut() {
                fields
                    .entry("daemon_running")
                    .or_insert(json!(daemon_running));
            }
            print_json(&status, true);
        }
        StatusAnswer::Grants(status) => {
            print!("{}", permission_status_text(&status, cli_name, socket));
        }
        // No reliable answer. Emit NO accessibility/screen_recording booleans,
        // so nothing downstream can misread a false "on".
        StatusAnswer::Unavailable => {
            let (reason, next_step) =
                permission_status_unavailable(cli_name, daemon_running, socket);
            if json {
                let status = json!({
                    "daemon_running": daemon_running,
                    "status": "unknown",
                    "reason": reason,
                    "next_step": next_step,
                });
                print_json(&status, true);
            } else {
                println!("{reason}\nNext: {next_step}");
            }
        }
    }
}

/// The grants for `doctor`, or `None` without a reliable answer.
#[cfg(target_os = "macos")]
pub(crate) fn current() -> Option<Value> {
    let (_, answer) = query_status(
        None,
        true,
        crate::serve::is_daemon_listening,
        crate::serve::send_request,
        read_permissions_via_launchservices,
    );
    match answer {
        StatusAnswer::Grants(status) => Some(status),
        _ => None,
    }
}

fn daemon_permission_status(result: &Value, json: bool) -> Option<Value> {
    let status = result.get("structuredContent")?;
    // Only macOS uses the grant formatter. Windows and Linux supply their
    // own human-readable text and report capabilities in structuredContent.
    let native = (status["uia"].is_boolean() && status["post_message"].is_boolean())
        || (status["x11"].is_boolean() && status["wayland"].is_boolean());
    (status.get("accessibility").is_some() || (json && native)).then(|| status.clone())
}

/// Trust the booleans only when they belong to the Cua Driver app itself
/// (`driver-daemon`): otherwise they are the launching app's grants. A
/// missing `source` (non-macOS, no per-app permissions) is trusted as-is.
#[cfg(any(target_os = "macos", test))]
fn answers_for_cua_driver(status: &Value) -> bool {
    status["source"]["attribution"]
        .as_str()
        .is_none_or(|attribution| attribution == "driver-daemon")
}

/// Read the status by starting the installed app briefly in the background.
#[cfg(target_os = "macos")]
fn read_permissions_via_launchservices() -> Option<Value> {
    if !std::path::Path::new(&crate::bundle::app_bundle_path()).exists() {
        return None;
    }
    launchservices_permission_host(false, false)
        .ok()
        .filter(answers_for_cua_driver)
}

/// Why no reliable status is available, and the one thing to do next.
fn permission_status_unavailable(
    cli_name: &str,
    is_listening: bool,
    explicit_socket: Option<&str>,
) -> (String, String) {
    if let Some(socket) = explicit_socket {
        if is_listening {
            return (
                format!("Cua Driver on {socket} is running but didn't report its permissions."),
                format!(
                    "run `{cli_name} status --socket {}` to check the connection.",
                    tools::shell_argument(socket)
                ),
            );
        }
        return (
            format!("Couldn't read Cua Driver's permissions: nothing is listening on {socket}."),
            tools::daemon_start_hint(socket),
        );
    }
    #[cfg(target_os = "macos")]
    {
        let app_path = crate::bundle::app_bundle_path();
        if !std::path::Path::new(&app_path).exists() {
            return (
                format!("Cua Driver isn't installed in Applications ({app_path} is missing)."),
                "install it with `curl -fsSL https://cua.ai/driver/install.sh | bash`.".to_owned(),
            );
        }
        (
            "Couldn't read Cua Driver's permissions: the app didn't answer.".to_owned(),
            format!("run `{cli_name} permissions grant`, which opens a guide and checks again."),
        )
    }
    #[cfg(not(target_os = "macos"))]
    {
        if is_listening {
            return (
                "Cua Driver is running but didn't report its permissions.".to_owned(),
                format!("run `{cli_name} doctor` to check the connection."),
            );
        }
        (
            "Couldn't read Cua Driver's permissions: Cua Driver isn't running.".to_owned(),
            format!("start it with `{cli_name} serve`, then run this again."),
        )
    }
}

/// The plain-words status a person reads.
fn permission_status_text(status: &Value, cli_name: &str, explicit_socket: Option<&str>) -> String {
    let on_off = |on| if on { "✅ on" } else { "❌ off" };
    let ax = flag(status, "accessibility");
    let sr = flag(status, "screen_recording");
    let per_app = ax && status["accessibility_scope"] == "per_app";

    let mut out = format!(
        "Accessibility (use your mouse and keyboard): {}{}\n",
        on_off(ax),
        if per_app { " (selected apps only)" } else { "" }
    );
    if per_app {
        out += "  Unselected apps are denied, and selected apps set to Ask First still need your approval.\n";
    }
    out += &format!(
        "Screen Recording (see your screen):          {}\n",
        on_off(sr)
    );
    let verified_on = direct_capture_verified_on(status);
    let screenshot = match (status["screen_recording_capturable"].as_bool(), verified_on) {
        (Some(true), _) => Some("✅ works".to_owned()),
        (Some(false), _) => Some("❌ failed".to_owned()),
        (None, Some(day)) => Some(format!(
            "✅ worked on {day} (checked by `{cli_name} permissions grant`)"
        )),
        (None, None) => sr.then(|| "not checked yet".to_owned()),
    };
    if let Some(screenshot) = screenshot {
        out += &format!("Test screenshot:                             {screenshot}\n");
    }
    if sr && status["screen_recording_capturable"] == false {
        out += "  Screen Recording is on, but a test screenshot still failed.\n";
    }

    let source = &status["source"];
    let next = match source["attribution"].as_str() {
        Some("host") => {
            out += "These are the permissions of the app Cua Driver runs inside.\n";
            "turn them on for the app Cua Driver runs inside.".to_owned()
        }
        Some("caller") => {
            let starter = source["responsible_bundle_id"]
                .as_str()
                .or_else(|| source["responsible_executable"].as_str())
                .unwrap_or("the app that started Cua Driver");
            out += &format!(
                "These are the permissions of {starter}, not the Cua Driver app. \
                 Cua Driver uses them for as long as it runs this way.\n"
            );
            let socket = explicit_socket
                .map(|socket| format!(" --socket {}", tools::shell_argument(socket)))
                .unwrap_or_default();
            format!(
                "turn them on for {starter}, or run `{cli_name} stop{socket}` and then \
                 `{cli_name} permissions grant` to use Cua Driver's own permissions."
            )
        }
        _ => {
            if status["direct_capture_status"] == "not_checked" && verified_on.is_none() && ax && sr
            {
                out += &format!("Next: run `{cli_name} permissions grant`.\n");
            }
            format!("run `{cli_name} permissions grant`.")
        }
    };
    if !(ax && sr) {
        out += &format!("Next: {next}\n");
    }
    out
}

/// The UTC day of the last successful `permissions grant` test screenshot.
/// The platform clears this record whenever a later probe fails.
fn direct_capture_verified_on(status: &Value) -> Option<&str> {
    status["direct_capture_verification"]["verified_at"]
        .as_str()?
        .get(..10)
}

/// Whether an earlier `permissions grant` had already recorded a working
/// test screenshot, read from the status taken before this run's probe. A
/// record means macOS may have answered from its saved consent without asking.
#[cfg(any(target_os = "macos", test))]
fn permission_grant_direct_capture_history(before: &Value) -> String {
    match direct_capture_verified_on(before) {
        Some(day) => format!(
            "A test screenshot had already worked on {day}, so macOS may not have asked again."
        ),
        None => {
            "This is the first working test screenshot recorded for this Cua Driver.".to_owned()
        }
    }
}

fn flag(status: &Value, key: &str) -> bool {
    status[key] == true
}

#[cfg(any(target_os = "macos", test))]
fn permission_grant_is_ready(status: &Value) -> bool {
    flag(status, "accessibility")
        && flag(status, "screen_recording")
        && flag(status, "screen_recording_capturable")
        && status.get("direct_capture_verification_error").is_none()
        && status["direct_capture_verification"].is_object()
}

#[cfg(any(target_os = "macos", test))]
fn permission_grant_needs_direct_capture(status: &Value) -> bool {
    flag(status, "screen_recording") && !flag(status, "screen_recording_capturable")
}

#[cfg(any(target_os = "macos", test))]
fn permission_status_request() -> crate::serve::DaemonRequest {
    tools::tool_request(
        "check_permissions",
        json!({ "prompt": false, "probe_direct_capture": false }),
    )
}

/// Handle the private LaunchServices child used by `permissions grant`.
///
/// This runs before ordinary CLI wrapping and never opens a daemon socket. The
/// app bundle asks macOS for the grants under its own responsible-process
/// identity, and macOS remains the only surface that can approve them.
#[cfg(target_os = "macos")]
pub fn run_permissions_host_request_if_requested() -> Option<i32> {
    use std::io::Write as _;
    use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};

    let args = std::env::args().skip(1).collect::<Vec<_>>();
    if args.first().map(String::as_str) != Some(platform_macos::tools::PERMISSIONS_HOST_REQUEST_ARG)
    {
        return None;
    }
    if !crate::bundle::is_executable_inside_cuadriver_app() {
        eprintln!("permission host request requires the installed CuaDriver app bundle");
        return Some(77);
    }
    let result_file = args
        .windows(2)
        .find(|pair| pair[0] == "--result-file")
        .map(|pair| pair[1].clone());
    let Some(result_file) = result_file else {
        eprintln!("permission host request omitted --result-file");
        return Some(64);
    };
    let result_path = std::path::Path::new(&result_file);
    let expected_parent = std::fs::canonicalize(std::env::temp_dir()).ok();
    let actual_parent = result_path.parent().and_then(|parent| {
        std::fs::canonicalize(parent)
            .ok()
            .or_else(|| Some(parent.to_path_buf()))
    });
    let valid_name = result_path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with("cua-driver-permissions-") && name.ends_with(".json"));
    if !valid_name || expected_parent != actual_parent {
        eprintln!("permission host result path is outside the private temporary-file namespace");
        return Some(64);
    }
    let probe_direct_capture = args.iter().any(|arg| arg == "--probe-direct-capture");
    let prompt = !args.iter().any(|arg| arg == "--status-only");
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("permission host runtime failed: {error}");
            return Some(70);
        }
    };
    let result = runtime.block_on(
        platform_macos::tools::request_permissions_from_launchservices_host(
            prompt,
            probe_direct_capture,
        ),
    );
    let payload = match serde_json::to_vec(&result) {
        Ok(payload) => payload,
        Err(error) => {
            eprintln!("permission host result serialization failed: {error}");
            return Some(70);
        }
    };
    let write_result = std::fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(result_path)
        .and_then(|mut file| {
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
            file.write_all(&payload)
        });
    match write_result {
        Ok(()) => Some(0),
        Err(error) => {
            eprintln!("permission host result write failed: {error}");
            Some(74)
        }
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn request_permissions_via_launchservices(
    probe_direct_capture: bool,
) -> Result<Value, String> {
    launchservices_permission_host(true, probe_direct_capture)
}

/// Start the installed app through LaunchServices (so it is its own
/// responsible process), let it read — and with `prompt`, request the next
/// missing permission — and return its structured status.
#[cfg(target_os = "macos")]
fn launchservices_permission_host(
    prompt: bool,
    probe_direct_capture: bool,
) -> Result<Value, String> {
    use std::fs::OpenOptions;
    use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
    use std::process::{Command as ProcessCommand, Stdio};
    use std::time::{SystemTime, UNIX_EPOCH};

    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| format!("system clock unavailable: {error}"))?
        .as_nanos();
    let result_file = std::env::temp_dir().join(format!(
        "cua-driver-permissions-{}-{nonce}.json",
        std::process::id()
    ));
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&result_file)
        .map_err(|error| format!("create permission result file: {error}"))?;
    file.set_permissions(std::fs::Permissions::from_mode(0o600))
        .map_err(|error| format!("secure permission result file: {error}"))?;

    let app_name = crate::bundle::app_name();
    let app_path = crate::bundle::app_bundle_path();
    let mut args = vec![
        "-n".to_owned(),
        "-W".to_owned(),
        "-g".to_owned(),
        app_path.to_owned(),
        "--args".to_owned(),
        platform_macos::tools::PERMISSIONS_HOST_REQUEST_ARG.to_owned(),
        "--result-file".to_owned(),
        result_file.to_string_lossy().into_owned(),
    ];
    if probe_direct_capture {
        args.push("--probe-direct-capture".to_owned());
    }
    if !prompt {
        args.push("--status-only".to_owned());
    }
    let mut child = ProcessCommand::new("/usr/bin/open")
        .args(&args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("launch {app_name} permission host: {error}"))?;
    let status = {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(180);
        loop {
            match child.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Ok(None) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
                Ok(None) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break Err(format!(
                        "{app_name} permission host timed out after 180 seconds"
                    ));
                }
                Err(error) => break Err(format!("wait for {app_name} permission host: {error}")),
            }
        }
    };
    let payload = status.and_then(|status| {
        if !status.success() {
            return Err(format!(
                "{app_name} permission host exited with {:?}",
                status.code()
            ));
        }
        std::fs::read(&result_file).map_err(|error| format!("read permission host result: {error}"))
    });
    let _ = std::fs::remove_file(&result_file);
    let payload = payload?;
    let result: Value = serde_json::from_slice(&payload)
        .map_err(|error| format!("parse permission host result: {error}"))?;
    result
        .get("structuredContent")
        .cloned()
        .ok_or_else(|| "permission host returned no structured status".to_owned())
}

/// Launch CuaDriver via LaunchServices so the permission prompt attributes to
/// com.trycua.driver, wait (user-paced) for the daemon to come up — its socket
/// only appears once the permissions gate passes, i.e. the grant was given —
/// then report the driver's own status.
#[cfg(target_os = "macos")]
pub(super) fn grant() {
    let cli_name = crate::bundle::cli_name();
    let app_name = crate::bundle::app_name();
    let app_path = crate::bundle::app_bundle_path();
    let bundle_id = crate::bundle::bundle_id();
    let socket = crate::serve::default_socket_path();
    let daemon_already_running = crate::serve::is_daemon_listening(&socket);
    if daemon_already_running {
        println!("Cua Driver is running. Checking its permissions…");
        println!(
            "If a switch is off, macOS shows a prompt and Cua Driver appears in \
                 System Settings. Turn its switch on there."
        );
    } else {
        println!("Opening Cua Driver to set up its permissions.");
        println!(
            "A small window walks you through two switches in System Settings: \
                 Accessibility, then Screen Recording. This command continues by itself."
        );
        if let Err(e) = super::daemon::launch_daemon_and_wait(&socket, 180, &[]) {
            eprintln!("\nCua Driver didn't start: {e}");
            eprintln!(
                    "Turn on Cua Driver under Accessibility and Screen Recording in \
                     System Settings → Privacy & Security, then run `{cli_name} permissions grant` again."
                );
            exit(1);
        }
    }
    // Since #1761 the daemon binds its socket IMMEDIATELY — before the
    // permissions gate completes — so the first `check_permissions`
    // query returns "pending" while the grant is still missing. First poll
    // only the non-prompting TCC preflight booleans. Direct
    // ScreenCaptureKit access has its own Tahoe consent and is requested
    // explicitly below, after we explain the system dialog.
    //
    // The gate uses short-lived probes because `AXIsProcessTrusted` is
    // cached per process. While those probes are pending, the stable daemon
    // rejects tool calls with a retryable response; tolerate that state
    // rather than bailing on the first non-success response.
    let req = permission_status_request();
    // A dedicated LaunchServices child requests the grants under the
    // CuaDriver app identity. No prompt-capable method exists on the
    // agent-reachable daemon socket.
    let staged_status = request_permissions_via_launchservices(false).ok();
    let poll_deadline = std::time::Instant::now() + std::time::Duration::from_secs(180);
    let mut ax = staged_status
        .as_ref()
        .is_some_and(|status| flag(status, "accessibility"));
    let mut sr = staged_status
        .as_ref()
        .is_some_and(|status| flag(status, "screen_recording"));
    // The request above asks for one permission (Accessibility first).
    // Screen Recording is asked for once Accessibility is on, so macOS
    // never has two Cua Driver prompts up at once. A Cua Driver we just
    // started runs its own guide, which asks at that moment; only an
    // already-running one (its guide long finished) needs us to ask.
    let mut asked_screen_recording = ax || !daemon_already_running;
    loop {
        if let Some(structured) = crate::serve::send_request(&socket, &req)
            .ok()
            .filter(|r| r.ok)
            .and_then(|r| r.result)
            .and_then(|res| res.get("structuredContent").cloned())
        {
            ax = flag(&structured, "accessibility");
            sr = flag(&structured, "screen_recording");
            if ax && sr {
                break;
            }
        }
        if ax && !sr && !asked_screen_recording {
            asked_screen_recording = true;
            println!("Accessibility is on. Next: Screen Recording.");
            let _ = request_permissions_via_launchservices(false);
        }
        // `send_request` returning None / !ok means the daemon is still
        // gated or briefly unavailable — keep polling.
        if std::time::Instant::now() >= poll_deadline {
            break;
        }
        std::thread::sleep(std::time::Duration::from_secs(2));
    }
    if !(ax && sr) {
        let missing = match (ax, sr) {
            (false, false) => "Accessibility and Screen Recording",
            (false, true) => "Accessibility",
            (true, false) => "Screen Recording",
            (true, true) => unreachable!(),
        };
        println!("\nStill off after 3 minutes: {missing}.");
        println!(
            "Turn on Cua Driver in System Settings \u{2192} Privacy & Security, then \
                 run `{cli_name} permissions grant` again."
        );
        if !sr {
            println!(
                "If Cua Driver isn't in the Screen & System Audio Recording list, click +, \
                     choose {app_path}, and turn it on."
            );
        }
        println!(
            "Nobody at this Mac? With Screen Sharing on, `{cli_name} permissions vnc` \
                 can approve the prompts from here or another computer."
        );
        exit(1);
    }

    println!("\nAccessibility and Screen Recording are on.");
    println!(
        "Last check: macOS may ask whether Cua Driver can take screenshots without \
             showing a picker each time. Click Allow. Cua Driver records screen video only, \
             never audio, and this gives it no access to your browser data."
    );
    println!("Taking a test screenshot…");

    let direct_status = request_permissions_via_launchservices(true).ok();
    if let Some((status, error)) = direct_status.as_ref().and_then(|status| {
        status
            .get("direct_capture_verification_error")
            .and_then(|error| error.get("message"))
            .and_then(Value::as_str)
            .map(|error| (status, error))
    }) {
        if flag(status, "screen_recording_capturable") {
            eprintln!(
                "\n❌ Direct capture worked, but its verification could not be recorded: {error}"
            );
        } else {
            eprintln!(
                    "\n❌ Direct capture failed, and the previous verification could not be cleared: {error}"
                );
        }
        exit(1);
    }

    if direct_status
        .as_ref()
        .is_some_and(permission_grant_is_ready)
    {
        if let Some(before) = staged_status.as_ref() {
            println!("\n{}", permission_grant_direct_capture_history(before));
        }
        println!("`{cli_name} permissions status` now shows when this check last worked.");
        println!("✅ All set. Cua Driver can now use this Mac.");
        return;
    }

    eprintln!("\n❌ Cua Driver still can't take a screenshot.");
    if direct_status
        .as_ref()
        .is_some_and(permission_grant_needs_direct_capture)
    {
        eprintln!(
            "Screen Recording is on, but the \"screenshots without a picker\" question \
                 was declined or the test screenshot failed."
        );
    }
    eprintln!(
        "In System Settings \u{2192} Privacy & Security \u{2192} Screen & System Audio Recording, \
             turn on {app_name}, then run `{cli_name} permissions grant` again."
    );
    eprintln!("If it's already on, clear macOS's saved answer and try again:");
    eprintln!("  tccutil reset ScreenCapture {bundle_id}");
    eprintln!("  {cli_name} stop");
    eprintln!("  {cli_name} permissions grant");
    exit(1);
}

#[cfg(not(target_os = "macos"))]
pub(super) fn grant() {
    eprintln!("`cua-driver permissions grant` is macOS-only.");
    exit(1);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permission_grant_requires_live_capture_probe() {
        let stale = json!({
            "accessibility": true,
            "screen_recording": true,
            "screen_recording_capturable": false
        });

        assert!(!permission_grant_is_ready(&stale));
        assert!(permission_grant_needs_direct_capture(&stale));
    }

    #[test]
    fn permission_grant_accepts_all_live_checks() {
        let ready = json!({
            "accessibility": true,
            "screen_recording": true,
            "screen_recording_capturable": true,
            "direct_capture_verification": {}
        });

        assert!(permission_grant_is_ready(&ready));
        assert!(!permission_grant_needs_direct_capture(&ready));
    }

    #[test]
    fn permission_grant_rejects_verification_errors_with_stale_evidence() {
        let failed = json!({
            "accessibility": true,
            "screen_recording": true,
            "screen_recording_capturable": true,
            "direct_capture_verification": {},
            "direct_capture_verification_error": {
                "code": "direct_capture_verification_store_failed",
                "message": "read-only evidence store"
            }
        });

        assert!(!permission_grant_is_ready(&failed));
    }

    #[test]
    fn permission_grant_missing_live_probe_is_not_ready() {
        let incomplete = json!({
            "accessibility": true,
            "screen_recording": true
        });

        assert!(!permission_grant_is_ready(&incomplete));
    }

    #[test]
    fn permission_status_request_is_read_only_and_uses_the_public_tool_route() {
        let status = permission_status_request();
        assert_eq!(status.method, "call");
        assert_eq!(status.name.as_deref(), Some("check_permissions"));
        let args = status.args.expect("status request args");
        assert_eq!(args.get("prompt"), Some(&json!(false)));
        assert_eq!(args.get("probe_direct_capture"), Some(&json!(false)));
    }

    #[test]
    fn permission_status_preserves_native_fields_without_macos_grants() {
        use serde_json::json;

        for status in [
            json!({
                "uia": true, "post_message": true, "elevated": true,
                "integrity_level": "High", "integrity_level_rid": 12288,
            }),
            json!({
                "uia": true, "post_message": true, "elevated": false,
                "integrity_level": "Unavailable", "integrity_level_rid": null,
            }),
            json!({"x11": false, "wayland": true, "atspi": false, "xsend_event": false}),
        ] {
            let result = json!({"structuredContent": status});
            assert_eq!(daemon_permission_status(&result, true), Some(status));
        }
        assert_eq!(
            daemon_permission_status(&json!({"structuredContent": {}}), true),
            None
        );
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn permission_status_distinguishes_a_missing_reply_from_a_stopped_driver() {
        let (reason, next) = permission_status_unavailable("cua-driver", true, None);
        assert_eq!(
            reason,
            "Cua Driver is running but didn't report its permissions."
        );
        assert!(next.contains("cua-driver doctor"));
        let (reason, next) = permission_status_unavailable("cua-driver", false, None);
        assert!(reason.contains("isn't running"));
        assert!(next.contains("cua-driver serve"));
    }

    #[test]
    fn permission_status_trusts_only_cua_drivers_own_answer() {
        let own = json!({"source": {"attribution": "driver-daemon"}});
        let terminal = json!({"source": {"attribution": "caller"}});
        let host = json!({"source": {"attribution": "host"}});
        assert!(answers_for_cua_driver(&own));
        assert!(!answers_for_cua_driver(&terminal));
        assert!(!answers_for_cua_driver(&host));
        // No per-app permissions (not macOS): nothing to misattribute.
        assert!(answers_for_cua_driver(&json!({})));
    }

    #[test]
    fn permission_status_text_says_when_direct_capture_was_last_verified() {
        let verified = json!({
            "accessibility": true,
            "screen_recording": true,
            "screen_recording_capturable": null,
            "direct_capture_status": "not_checked",
            "direct_capture_verification": {
                "source": "permissions_grant",
                "verified_at": "2026-08-05T09:30:00Z",
                "bundle_id": "com.trycua.driver.local"
            },
            "source": {"attribution": "driver-daemon"},
        });
        let text = permission_status_text(&verified, "cua-driver-local", None);
        assert!(
            text.contains(
                "Test screenshot:                             ✅ worked on 2026-08-05 \
                 (checked by `cua-driver-local permissions grant`)"
            ),
            "{text}"
        );

        let unverified = json!({
            "accessibility": true,
            "screen_recording": true,
            "screen_recording_capturable": null,
            "direct_capture_status": "not_checked",
        });
        let text = permission_status_text(&unverified, "cua-driver-local", None);
        assert!(text.contains("Test screenshot:                             not checked yet"));
        assert!(text.contains("Next: run `cua-driver-local permissions grant`."));
    }

    #[test]
    fn permission_grant_says_whether_direct_capture_was_verified_before() {
        let earlier = json!({
            "direct_capture_verification": {
                "source": "permissions_grant",
                "verified_at": "2026-08-05T09:30:00Z",
                "bundle_id": "com.trycua.driver"
            }
        });
        assert_eq!(
            permission_grant_direct_capture_history(&earlier),
            "A test screenshot had already worked on 2026-08-05, so macOS may not have asked again."
        );
        assert_eq!(
            permission_grant_direct_capture_history(&json!({})),
            "This is the first working test screenshot recorded for this Cua Driver."
        );
    }

    #[test]
    fn permission_status_text_is_plain_and_gives_one_next_step() {
        let off = json!({
            "accessibility": true,
            "screen_recording": false,
            "source": {"attribution": "driver-daemon"},
        });
        let text = permission_status_text(&off, "cua-driver", None);
        assert!(text.contains("Accessibility (use your mouse and keyboard): ✅ on"));
        assert!(text.contains("Screen Recording (see your screen):          ❌ off"));
        assert_eq!(text.matches("Next:").count(), 1);
        assert!(text.contains("Next: run `cua-driver permissions grant`."));

        let on = json!({
            "accessibility": true,
            "accessibility_scope": "all_apps",
            "screen_recording": true,
            "screen_recording_capturable": true,
        });
        let text = permission_status_text(&on, "cua-driver", None);
        assert!(!text.contains("Next:"));
        assert!(text.contains("Accessibility (use your mouse and keyboard): ✅ on\n"));
        assert!(text.contains("Test screenshot"));

        let per_app = json!({
            "accessibility": true,
            "accessibility_scope": "per_app",
            "screen_recording": true,
            "screen_recording_capturable": true,
            "source": {"attribution": "driver-daemon"},
        });
        let per_app_text = permission_status_text(&per_app, "cua-driver", None);
        assert!(
            per_app_text.contains(
                "Accessibility (use your mouse and keyboard): ✅ on (selected apps only)"
            ),
            "{per_app_text}"
        );
        assert!(
            per_app_text.contains(
                "Unselected apps are denied, and selected apps set to Ask First still need your approval."
            ),
            "{per_app_text}"
        );
        assert!(!per_app_text.contains("Next:"));

        for text in [
            permission_status_text(&off, "cua-driver", None),
            permission_status_text(&on, "cua-driver", None),
            per_app_text,
            permission_status_unavailable("cua-driver", false, None).0,
            permission_status_unavailable("cua-driver", false, None).1,
        ] {
            for banned in ["TCC", "daemon", "unknown", "CuaDriver ", "AX "] {
                assert!(!text.contains(banned), "{text:?} contains {banned:?}");
            }
        }
    }

    /// #4802: a daemon started inside another app's process tree uses that
    /// app's grants, so status names that app and how to switch.
    #[test]
    fn permission_status_text_names_the_app_whose_grants_the_daemon_uses() {
        let started_by_host = json!({
            "accessibility": true,
            "screen_recording": false,
            "source": {
                "attribution": "caller",
                "pid": 500,
                "responsible_pid": 42,
                "responsible_bundle_id": "com.example.host",
            },
        });
        let text = permission_status_text(&started_by_host, "cua-driver", None);
        assert!(
            text.contains("These are the permissions of com.example.host, not the Cua Driver app."),
            "{text}"
        );
        assert!(
            text.contains(
                "Next: turn them on for com.example.host, or run `cua-driver stop` and then \
                 `cua-driver permissions grant` to use Cua Driver's own permissions."
            ),
            "{text}"
        );
        assert_eq!(text.matches("Next:").count(), 1);

        let custom_text =
            permission_status_text(&started_by_host, "cua-driver", Some("/tmp/custom.sock"));
        assert!(
            custom_text.contains(
                "Next: turn them on for com.example.host, or run \
                 `cua-driver stop --socket /tmp/custom.sock` and then \
                 `cua-driver permissions grant` to use Cua Driver's own permissions."
            ),
            "{custom_text}"
        );

        let granted = json!({
            "accessibility": true,
            "screen_recording": true,
            "source": {"attribution": "caller", "responsible_executable": "/opt/host/bin/agent"},
        });
        let text = permission_status_text(&granted, "cua-driver", None);
        assert!(
            text.contains("permissions of /opt/host/bin/agent"),
            "{text}"
        );
        assert!(!text.contains("Next:"), "{text}");

        let embedded = json!({
            "accessibility": false,
            "screen_recording": true,
            "source": {"attribution": "host"},
        });
        let text = permission_status_text(&embedded, "cua-driver", None);
        assert!(
            text.contains("Next: turn them on for the app Cua Driver runs inside."),
            "{text}"
        );
        assert!(!text.contains("permissions grant"), "{text}");
        for banned in ["TCC", "daemon", "unknown", "CuaDriver ", "AX "] {
            assert!(!text.contains(banned), "{text:?} contains {banned:?}");
        }
    }

    #[test]
    fn permissions_status_queries_an_explicit_socket_without_fallback() {
        let expected = json!({
            "accessibility": true,
            "screen_recording": false,
            "source": {"attribution": "host"},
        });
        let mut probed = None;
        let mut requested = None;
        let output = query_status(
            Some("/tmp/custom.sock"),
            true,
            |path| {
                probed = Some(path.to_owned());
                true
            },
            |path, req| {
                requested = Some((
                    path.to_owned(),
                    req.method.clone(),
                    req.name.clone(),
                    req.args.clone(),
                ));
                Ok(crate::serve::DaemonResponse {
                    ok: true,
                    result: Some(json!({ "structuredContent": expected })),
                    error: None,
                    exit_code: None,
                })
            },
            || panic!("launchservices fallback must not run for an explicit socket"),
        );
        assert_eq!(probed.as_deref(), Some("/tmp/custom.sock"));
        assert_eq!(
            requested,
            Some((
                "/tmp/custom.sock".to_owned(),
                "call".to_owned(),
                Some("check_permissions".to_owned()),
                Some(json!({ "prompt": false })),
            ))
        );
        assert_eq!(output, (true, StatusAnswer::Grants(expected)));
    }

    #[test]
    fn permissions_status_explicit_socket_never_falls_back_when_unavailable() {
        // Nothing listening on the selected socket.
        let mut probed = None;
        let missing = query_status(
            Some("/tmp/missing.sock"),
            true,
            |path| {
                probed = Some(path.to_owned());
                false
            },
            |_, _| panic!("send_request must not run when daemon is not listening"),
            || panic!("launchservices fallback must not run for an explicit socket"),
        );
        assert_eq!(probed.as_deref(), Some("/tmp/missing.sock"));
        assert_eq!(missing, (false, StatusAnswer::Unavailable));

        // Selected socket is listening, but transport fails.
        let transport_err = query_status(
            Some("/tmp/broken.sock"),
            true,
            |_| true,
            |_, _| Err(anyhow::anyhow!("connection reset")),
            || panic!("launchservices fallback must not run for an explicit socket"),
        );
        assert_eq!(transport_err, (true, StatusAnswer::Unavailable));

        // Selected socket is listening, but returns ok = false.
        let rejected = query_status(
            Some("/tmp/gated.sock"),
            true,
            |_| true,
            |_, _| {
                Ok(crate::serve::DaemonResponse {
                    ok: false,
                    result: None,
                    error: Some("permissions_pending".to_owned()),
                    exit_code: Some(1),
                })
            },
            || panic!("launchservices fallback must not run for an explicit socket"),
        );
        assert_eq!(rejected, (true, StatusAnswer::Unavailable));

        // Non-macOS text-only response from an explicit socket is preserved.
        let raw_text = query_status(
            Some("/tmp/linux.sock"),
            false,
            |_| true,
            |_, _| {
                Ok(crate::serve::DaemonResponse {
                    ok: true,
                    result: Some(json!({
                        "content": [{"type": "text", "text": "Wayland ready"}],
                        "structuredContent": {"x11": false, "wayland": true},
                    })),
                    error: None,
                    exit_code: None,
                })
            },
            || panic!("launchservices fallback must not run for an explicit socket"),
        );
        assert_eq!(
            raw_text,
            (true, StatusAnswer::Text(vec!["Wayland ready".to_owned()]))
        );
    }

    #[test]
    fn permissions_status_default_socket_uses_fallback_only_when_needed() {
        let mut fallback_called = false;
        let fallback = json!({
            "accessibility": true,
            "screen_recording": true,
            "source": {"attribution": "driver-daemon"},
        });
        let output = query_status(
            None,
            true,
            |path| {
                assert_eq!(path, crate::serve::default_socket_path());
                false
            },
            |_, _| panic!("send_request must not run when daemon is not listening"),
            || {
                fallback_called = true;
                Some(fallback.clone())
            },
        );
        assert!(fallback_called);
        assert_eq!(output, (false, StatusAnswer::Grants(fallback)));

        let live = json!({
            "accessibility": false,
            "screen_recording": true,
            "source": {"attribution": "driver-daemon"},
        });
        let from_daemon = query_status(
            None,
            true,
            |_| true,
            |_, _| {
                Ok(crate::serve::DaemonResponse {
                    ok: true,
                    result: Some(json!({ "structuredContent": live })),
                    error: None,
                    exit_code: None,
                })
            },
            || panic!("launchservices fallback must not run when daemon answered"),
        );
        assert_eq!(from_daemon, (true, StatusAnswer::Grants(live)));
    }

    #[test]
    fn permissions_status_unavailable_explicit_socket_names_the_socket() {
        let (reason, next) =
            permission_status_unavailable("cua-driver", false, Some("/tmp/custom.sock"));
        assert_eq!(
            reason,
            "Couldn't read Cua Driver's permissions: nothing is listening on /tmp/custom.sock."
        );
        assert_eq!(next, tools::daemon_start_hint("/tmp/custom.sock"));

        let (reply_reason, reply_next) =
            permission_status_unavailable("cua-driver", true, Some("/tmp/custom.sock"));
        assert_eq!(
            reply_reason,
            "Cua Driver on /tmp/custom.sock is running but didn't report its permissions."
        );
        assert_eq!(
            reply_next,
            "run `cua-driver status --socket /tmp/custom.sock` to check the connection."
        );

        for text in [&reason, &next, &reply_reason, &reply_next] {
            for banned in ["TCC", "daemon", "unknown", "CuaDriver ", "AX "] {
                assert!(!text.contains(banned), "{text:?} contains {banned:?}");
            }
        }

        #[cfg(unix)]
        {
            let (_, quoted_next) =
                permission_status_unavailable("cua-driver", true, Some("/tmp/my custom.sock"));
            assert!(
                quoted_next.contains("--socket '/tmp/my custom.sock'"),
                "{quoted_next}"
            );
        }
    }
}
