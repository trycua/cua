// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Make the LaunchServices call for `launch_app` from a clean child process.
//!
//! LaunchServices starts an app with the environment of the process that
//! asked for the launch, and merges `NSWorkspaceOpenConfiguration.environment`
//! over it. The configuration can add or override a variable but never
//! remove one: an empty string leaves `NAME=` set, and an `NSNull` value
//! makes the call throw. So when the driver itself makes the call, every
//! variable in the driver's environment (its settings, the session variables
//! of whatever started it, and any token or API key) reaches every app it
//! launches.
//!
//! The only way to give the app exactly the intended environment is to make
//! the call from a process whose own environment is already that
//! environment. The driver therefore spawns a dedicated, unprivileged helper
//! binary (`CuaDriver.app/Contents/Helpers/cua-launch-helper`, signed under
//! `com.trycua.driver.launch-helper`, or a sibling `cua-launch-helper` in
//! flat Cargo builds) with a cleared environment and only the launch
//! environment (see `launch_env`), instead of re-executing the main
//! Accessibility/Screen-Recording `cua-driver` binary. The helper reads one
//! [`LaunchRequest`] from stdin, makes the same NSWorkspace call, prints one
//! [`LaunchReply`] line and exits. The launched app sees the helper's
//! environment, which is the launch environment, plus the variables launchd
//! gives every app it starts, the same as a Finder launch.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::nsworkspace::{LaunchError, COMPLETION_TIMEOUT};

/// File name of the dedicated unprivileged LaunchServices helper binary.
pub const LAUNCH_HELPER_BIN: &str = "cua-launch-helper";

/// Prefix of the one stdout line that carries the helper's reply. Anything
/// else on stdout is ignored, so a stray print cannot be read as a reply.
const REPLY_MARKER: &str = "cua-launch-helper-reply ";

/// How long the driver waits for the helper beyond the helper's own launch
/// timeout, to cover process start and exit.
const HELPER_GRACE: Duration = Duration::from_secs(10);

const HELPER_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Largest request the helper accepts on stdin.
const MAX_REQUEST_BYTES: u64 = 1 << 20;

/// One launch, as the driver hands it to the helper.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct LaunchRequest {
    /// Bundle id, `.app` path or URL string of the app to launch.
    pub app: String,
    /// URLs handed to the app through `application(_:open:)`. Empty for a
    /// plain launch.
    pub urls: Vec<String>,
    /// argv entries for the launched process.
    pub arguments: Vec<String>,
    /// The complete environment of the launched app. It is also the
    /// helper's own process environment.
    pub environment: BTreeMap<String, String>,
    pub creates_new_instance: bool,
    pub apple_event_bundle_id: Option<String>,
}

/// The helper's answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub(crate) enum LaunchReply {
    Launched { pid: i32 },
    Failed { kind: FailureKind, message: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum FailureKind {
    Cocoa,
    NoApp,
    Timeout,
    BadUrl,
    Request,
}

impl From<&LaunchError> for LaunchReply {
    fn from(error: &LaunchError) -> Self {
        let (kind, message) = match error {
            LaunchError::Cocoa(message) => (FailureKind::Cocoa, message.clone()),
            LaunchError::NoApp => (FailureKind::NoApp, String::new()),
            LaunchError::Timeout => (FailureKind::Timeout, String::new()),
            LaunchError::BadUrl(message) => (FailureKind::BadUrl, message.clone()),
            LaunchError::Helper(message) => (FailureKind::Request, message.clone()),
        };
        LaunchReply::Failed { kind, message }
    }
}

impl LaunchReply {
    fn into_result(self) -> Result<i32, LaunchError> {
        match self {
            // Passed through as LaunchServices reported it, as before the
            // helper existed: an app that has already exited reports -1.
            LaunchReply::Launched { pid } => Ok(pid),
            LaunchReply::Failed { kind, message } => Err(match kind {
                FailureKind::Cocoa => LaunchError::Cocoa(message),
                FailureKind::NoApp => LaunchError::NoApp,
                FailureKind::Timeout => LaunchError::Timeout,
                FailureKind::BadUrl => LaunchError::BadUrl(message),
                FailureKind::Request => LaunchError::Helper(message),
            }),
        }
    }
}

/// How `launch` makes the LaunchServices call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LaunchPlan {
    /// From the dedicated `cua-launch-helper` executable, so the launched app
    /// sees only the launch environment and the main driver binary is never
    /// re-executed.
    CleanHelper(PathBuf),
    /// From this process, because no dedicated helper binary is installed
    /// alongside the current executable (for example, an SDK host embedding
    /// the driver directly). LaunchServices then gives the app this process's
    /// environment with the launch environment merged over it.
    InProcess,
}

/// Resolve the dedicated launch helper relative to `current_exe`:
/// 1. `<exe_dir>/../Helpers/cua-launch-helper` (only when `current_exe` lives
///    inside a macOS `<Name>.app/Contents/MacOS` directory),
/// 2. `<exe_dir>/cua-launch-helper` (flat/dev Cargo target directory).
///
/// Returns `None` when neither candidate is a regular, non-symlink executable
/// file distinct from `current_exe`, so `launch` never follows helper symlinks
/// or re-executes the current executable.
pub(crate) fn resolve_helper_binary(current_exe: &Path) -> Option<PathBuf> {
    let resolved_exe =
        std::fs::canonicalize(current_exe).unwrap_or_else(|_| current_exe.to_path_buf());
    let exe_dir = resolved_exe.parent()?;
    let bundle_helper = bundle_helper_path(exe_dir);
    let sibling_helper = exe_dir.join(LAUNCH_HELPER_BIN);
    bundle_helper
        .into_iter()
        .chain(std::iter::once(sibling_helper))
        .find(|candidate| is_executable_file(candidate) && !same_file(candidate, &resolved_exe))
}

fn bundle_helper_path(exe_dir: &Path) -> Option<PathBuf> {
    if exe_dir.file_name() != Some(OsStr::new("MacOS")) {
        return None;
    }
    let contents = exe_dir.parent()?;
    if contents.file_name() != Some(OsStr::new("Contents")) {
        return None;
    }
    let bundle = contents.parent()?;
    if bundle.extension() != Some(OsStr::new("app")) {
        return None;
    }
    Some(contents.join("Helpers").join(LAUNCH_HELPER_BIN))
}

fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::symlink_metadata(path)
        .is_ok_and(|meta| meta.file_type().is_file() && (meta.permissions().mode() & 0o111) != 0)
}

fn same_file(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    match (std::fs::metadata(a), std::fs::metadata(b)) {
        (Ok(ma), Ok(mb)) => ma.dev() == mb.dev() && ma.ino() == mb.ino(),
        _ => a == b,
    }
}

pub(crate) fn launch_plan(current_exe: Option<&Path>) -> LaunchPlan {
    match current_exe.and_then(resolve_helper_binary) {
        Some(helper) => LaunchPlan::CleanHelper(helper),
        None => LaunchPlan::InProcess,
    }
}

/// Run the launch and return the launched app's pid: from the dedicated
/// `cua-launch-helper` executable when present alongside this executable,
/// otherwise in-process (never re-executing `current_exe`).
pub(crate) fn launch(request: &LaunchRequest) -> Result<i32, LaunchError> {
    let current_exe = std::env::current_exe().ok();
    match launch_plan(current_exe.as_deref()) {
        LaunchPlan::CleanHelper(helper) => launch_with_helper(&helper, &[], request),
        LaunchPlan::InProcess => {
            static WARNED: std::sync::Once = std::sync::Once::new();
            WARNED.call_once(|| {
                tracing::warn!(
                    "no dedicated {LAUNCH_HELPER_BIN} binary found alongside this executable, so \
                     launch_app starts apps from the host process: they also inherit the host's \
                     own environment variables"
                );
            });
            super::nsworkspace::open_in_this_process(request)
        }
    }
}

/// The command that starts the helper: `helper args...` with the driver's
/// environment cleared and only the request's environment set.
pub(crate) fn helper_command(helper: &Path, args: &[&str], request: &LaunchRequest) -> Command {
    let mut command = Command::new(helper);
    command
        .args(args)
        .env_clear()
        .envs(&request.environment)
        // A helper must not keep the driver's working directory (which may
        // be the driver's private state directory) busy or visible.
        .current_dir("/")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

/// [`launch`] with an explicit helper executable and arguments, so tests can
/// stand in for the driver binary.
pub(crate) fn launch_with_helper(
    helper: &Path,
    args: &[&str],
    request: &LaunchRequest,
) -> Result<i32, LaunchError> {
    let payload = serde_json::to_vec(request)
        .map_err(|error| LaunchError::Helper(format!("cannot encode launch request: {error}")))?;
    let mut child = helper_command(helper, args, request)
        .spawn()
        .map_err(|error| LaunchError::Helper(format!("cannot start launch helper: {error}")))?;

    // The request is far below the pipe buffer size, so this never blocks
    // on a helper that has not started reading yet.
    if let Some(mut stdin) = child.stdin.take() {
        if let Err(error) = stdin.write_all(&payload) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(LaunchError::Helper(format!(
                "cannot send launch request: {error}"
            )));
        }
    }

    // Drain stdout and stderr on their own threads so a chatty helper can
    // never fill a pipe and stall.
    let stdout = child.stdout.take().map(drain);
    let stderr = child.stderr.take().map(drain);

    let deadline = Instant::now() + COMPLETION_TIMEOUT + HELPER_GRACE;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() >= deadline => {
                // `child` is the handle of the helper this call started and
                // has not reaped yet, so the kill cannot reach another
                // process.
                let _ = child.kill();
                let _ = child.wait();
                return Err(LaunchError::Timeout);
            }
            Ok(None) => std::thread::sleep(HELPER_POLL_INTERVAL),
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(LaunchError::Helper(format!(
                    "cannot wait for launch helper: {error}"
                )));
            }
        }
    };

    let stdout = stdout.map(join_drain).unwrap_or_default();
    let stderr = stderr.map(join_drain).unwrap_or_default();
    match parse_reply(&stdout) {
        Some(reply) => reply.into_result(),
        None => Err(LaunchError::Helper(format!(
            "launch helper exited with {status} and no reply: {}",
            stderr.trim()
        ))),
    }
}

fn drain(mut pipe: impl std::io::Read + Send + 'static) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = pipe.read_to_end(&mut bytes);
        String::from_utf8_lossy(&bytes).into_owned()
    })
}

fn join_drain(handle: std::thread::JoinHandle<String>) -> String {
    handle.join().unwrap_or_default()
}

/// The last reply on the helper's stdout. The reply runs from the marker
/// to the end of its line; text before the marker on the same line is
/// ignored.
fn parse_reply(stdout: &str) -> Option<LaunchReply> {
    stdout
        .lines()
        .rev()
        .find_map(|line| line.split_once(REPLY_MARKER).map(|(_, reply)| reply))
        .and_then(|json| serde_json::from_str(json).ok())
}

/// Read one request from `input`, launch via LaunchServices, and print the reply.
pub fn run_launch_helper(input: &mut impl std::io::Read) -> i32 {
    let reply = match read_request(input) {
        Ok(request) => match super::nsworkspace::open_in_this_process(&request) {
            Ok(pid) => LaunchReply::Launched { pid },
            Err(error) => LaunchReply::from(&error),
        },
        Err(message) => LaunchReply::Failed {
            kind: FailureKind::Request,
            message,
        },
    };
    print_reply(&reply)
}

pub(crate) fn print_reply(reply: &LaunchReply) -> i32 {
    match serde_json::to_string(reply) {
        Ok(json) => {
            let mut out = std::io::stdout().lock();
            let written = writeln!(out, "{REPLY_MARKER}{json}").and_then(|()| out.flush());
            match (written, reply) {
                (Ok(()), LaunchReply::Launched { .. }) => 0,
                (Ok(()), LaunchReply::Failed { .. }) => 1,
                (Err(_), _) => 2,
            }
        }
        Err(_) => 2,
    }
}

pub(crate) fn read_request(input: &mut impl std::io::Read) -> Result<LaunchRequest, String> {
    let mut bytes = Vec::new();
    input
        .take(MAX_REQUEST_BYTES)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("cannot read launch request: {error}"))?;
    serde_json::from_slice(&bytes).map_err(|error| format!("invalid launch request: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn write_file(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"#!/bin/sh\n").unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn helper_resolution_prefers_bundle_helpers_then_sibling_then_in_process() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let exe = root.join("CuaDriver.app/Contents/MacOS/cua-driver");
        write_file(&exe, 0o755);

        // Neither helper exists -> fall back to in-process, never re-exec current_exe.
        assert_eq!(launch_plan(Some(&exe)), LaunchPlan::InProcess);
        assert_eq!(launch_plan(None), LaunchPlan::InProcess);

        // Flat / Cargo sibling helper is used when no bundle helper exists.
        let sibling = root.join("CuaDriver.app/Contents/MacOS/cua-launch-helper");
        write_file(&sibling, 0o755);
        assert_eq!(launch_plan(Some(&exe)), LaunchPlan::CleanHelper(sibling));

        // Bundle helper (`../Helpers/cua-launch-helper`) takes precedence over sibling.
        let bundle_helper = root.join("CuaDriver.app/Contents/Helpers/cua-launch-helper");
        write_file(&bundle_helper, 0o755);
        assert_eq!(
            launch_plan(Some(&exe)),
            LaunchPlan::CleanHelper(bundle_helper.clone())
        );

        // Symlinked driver invocation resolves through to the bundle's helper.
        let symlink = root.join("bin/cua-driver");
        std::fs::create_dir_all(symlink.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&exe, &symlink).unwrap();
        assert_eq!(
            launch_plan(Some(&symlink)),
            LaunchPlan::CleanHelper(bundle_helper)
        );
    }

    #[test]
    fn helper_resolution_ignores_non_executable_directory_and_self() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let exe = root.join("CuaDriver.app/Contents/MacOS/cua-driver");
        write_file(&exe, 0o755);

        // Non-executable file and directory candidates are ignored.
        let bundle_helper = root.join("CuaDriver.app/Contents/Helpers/cua-launch-helper");
        write_file(&bundle_helper, 0o644);
        let sibling = root.join("CuaDriver.app/Contents/MacOS/cua-launch-helper");
        std::fs::create_dir_all(&sibling).unwrap();
        assert_eq!(launch_plan(Some(&exe)), LaunchPlan::InProcess);

        // A helper symlink pointing back to current_exe is refused so launch never self-re-execs.
        std::fs::remove_file(&bundle_helper).unwrap();
        std::os::unix::fs::symlink(&exe, &bundle_helper).unwrap();
        assert_eq!(launch_plan(Some(&exe)), LaunchPlan::InProcess);

        // Running from cua-launch-helper itself also refuses self-re-exec.
        let standalone_helper = root.join("target/debug/cua-launch-helper");
        write_file(&standalone_helper, 0o755);
        assert_eq!(launch_plan(Some(&standalone_helper)), LaunchPlan::InProcess);
    }

    #[test]
    fn helper_resolution_only_probes_parent_helpers_inside_app_bundle() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();

        // Bare binary under `<dir>/sub/cua-driver` must not traverse `../Helpers`.
        let bare_exe = root.join("sub/cua-driver");
        write_file(&bare_exe, 0o755);
        let stray_helper = root.join("Helpers/cua-launch-helper");
        write_file(&stray_helper, 0o755);
        assert_eq!(launch_plan(Some(&bare_exe)), LaunchPlan::InProcess);

        // `Contents/MacOS` outside an `.app` bundle (and nameless `.app`) must also not traverse.
        let non_app_exe = root.join("plain/Contents/MacOS/cua-driver");
        write_file(&non_app_exe, 0o755);
        write_file(
            &root.join("plain/Contents/Helpers/cua-launch-helper"),
            0o755,
        );
        assert_eq!(launch_plan(Some(&non_app_exe)), LaunchPlan::InProcess);

        let dot_app_exe = root.join(".app/Contents/MacOS/cua-driver");
        write_file(&dot_app_exe, 0o755);
        write_file(&root.join(".app/Contents/Helpers/cua-launch-helper"), 0o755);
        assert_eq!(launch_plan(Some(&dot_app_exe)), LaunchPlan::InProcess);

        // A genuine `<Name>.app/Contents/MacOS/cua-driver` picks up `Contents/Helpers`.
        let app_exe = root.join("App.app/Contents/MacOS/cua-driver");
        write_file(&app_exe, 0o755);
        let app_helper = root.join("App.app/Contents/Helpers/cua-launch-helper");
        write_file(&app_helper, 0o755);
        assert_eq!(
            launch_plan(Some(&app_exe)),
            LaunchPlan::CleanHelper(app_helper)
        );
    }

    #[test]
    fn helper_resolution_rejects_symlink_helper_pointing_to_unrelated_executable() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let exe = root.join("App.app/Contents/MacOS/cua-driver");
        write_file(&exe, 0o755);
        let unrelated = root.join("other/unrelated-bin");
        write_file(&unrelated, 0o755);

        let bundle_helper = root.join("App.app/Contents/Helpers/cua-launch-helper");
        std::fs::create_dir_all(bundle_helper.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&unrelated, &bundle_helper).unwrap();
        assert_eq!(launch_plan(Some(&exe)), LaunchPlan::InProcess);

        let sibling_helper = root.join("App.app/Contents/MacOS/cua-launch-helper");
        std::os::unix::fs::symlink(&unrelated, &sibling_helper).unwrap();
        assert_eq!(launch_plan(Some(&exe)), LaunchPlan::InProcess);
    }

    /// Variables a driver may hold that no launched app may ever see.
    const SECRETS: &[(&str, &str)] = &[
        ("CUA_API_KEY", "sk-cua-test-secret"),
        ("ANTHROPIC_API_KEY", "sk-ant-test-secret"),
        ("GITHUB_TOKEN", "ghp_test_secret"),
        ("SECRET_TOKEN_TEST", "do-not-leak"),
        ("CUA_DRIVER_TEST_SETTING", "driver-only"),
        ("SSH_CONNECTION", "192.0.2.1 50000 192.0.2.2 22"),
        ("XDG_CONFIG_HOME", "/var/driver/private-config"),
    ];

    /// Set when a copy of this test binary runs as a fake helper. Its value
    /// picks the role.
    const ROLE_ENV: &str = "CUA_LAUNCH_HELPER_TEST_ROLE";
    /// Where the "driver" role records what its helper saw.
    const OUT_ENV: &str = "CUA_LAUNCH_HELPER_TEST_OUT";

    fn test_exe() -> std::path::PathBuf {
        std::env::current_exe().unwrap()
    }

    /// libtest arguments that run exactly one test of this binary in a
    /// child process with its output on the real stdout.
    fn child_test_args(name: &str) -> Vec<&str> {
        vec!["--exact", name, "--nocapture", "--test-threads=1"]
    }

    fn request_with_env(environment: BTreeMap<String, String>) -> LaunchRequest {
        LaunchRequest {
            app: "com.example.probe".to_owned(),
            urls: vec![],
            arguments: vec![],
            environment,
            creates_new_instance: false,
            apple_event_bundle_id: None,
        }
    }

    /// The real launch environment for this user, plus the caller's
    /// explicit variables and the marker that selects a test role.
    fn launch_env_with(overrides: &[(&str, &str)]) -> BTreeMap<String, String> {
        let overrides: HashMap<String, String> = overrides
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        super::super::launch_env::current_user_launch_environment(&overrides)
            .into_iter()
            .collect()
    }

    /// Fake helper: instead of calling LaunchServices, report this
    /// process's own environment (what LaunchServices would merge into the
    /// app) through the normal reply path. A no-op unless started by a test.
    #[test]
    fn fake_helper_reports_its_environment() {
        if std::env::var(ROLE_ENV).as_deref() != Ok("report-env") {
            return;
        }
        let request = read_request(&mut std::io::stdin().lock()).expect("request");
        let own: BTreeMap<String, String> = std::env::vars().collect();
        // Encode the environment in the failure message, the one free-text
        // field of the protocol, so the real reply path is exercised.
        let message = serde_json::to_string(&(own, request)).unwrap();
        print_reply(&LaunchReply::Failed {
            kind: FailureKind::Cocoa,
            message,
        });
    }

    /// Run the parent side of a launch against the fake helper and return
    /// the helper's environment and the request it received.
    fn helper_view(request: &LaunchRequest) -> (BTreeMap<String, String>, LaunchRequest) {
        let exe = test_exe();
        let args =
            child_test_args("apps::launch_helper::tests::fake_helper_reports_its_environment");
        match launch_with_helper(&exe, &args, request) {
            Err(LaunchError::Cocoa(message)) => serde_json::from_str(&message).unwrap(),
            other => panic!("unexpected helper result: {other:?}"),
        }
    }

    /// "Driver" role: a copy of this test binary started WITH the secrets in
    /// its own environment runs the parent side of a launch and writes the
    /// helper's environment to `OUT_ENV`.
    #[test]
    fn driver_with_secrets_runs_a_launch() {
        if std::env::var(ROLE_ENV).as_deref() != Ok("driver") {
            return;
        }
        for (name, value) in SECRETS {
            assert_eq!(
                std::env::var(name).as_deref(),
                Ok(*value),
                "{name} set in the driver"
            );
        }
        let out = std::env::var(OUT_ENV).unwrap();
        let request = request_with_env(launch_env_with(&[
            (ROLE_ENV, "report-env"),
            ("CALLER_REQUESTED", "kept"),
        ]));
        let (helper_env, received) = helper_view(&request);
        std::fs::write(
            out,
            serde_json::to_vec(&(helper_env, received, request)).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn helper_environment_is_exactly_the_launch_environment_and_never_the_drivers() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("helper-env.json");
        let mut driver = Command::new(test_exe());
        driver
            .args(child_test_args(
                "apps::launch_helper::tests::driver_with_secrets_runs_a_launch",
            ))
            .env(ROLE_ENV, "driver")
            .env(OUT_ENV, &out)
            .envs(SECRETS.iter().copied());
        let output = driver.output().unwrap();
        assert!(
            output.status.success(),
            "driver child failed: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );

        type Seen = (BTreeMap<String, String>, LaunchRequest, LaunchRequest);
        let (helper_env, received, sent): Seen =
            serde_json::from_slice(&std::fs::read(&out).unwrap()).unwrap();

        for (name, value) in SECRETS {
            assert!(!helper_env.contains_key(*name), "{name} reached the helper");
            assert!(
                helper_env.values().all(|v| !v.contains(value)),
                "the value of {name} reached the helper"
            );
            assert!(
                !received.environment.contains_key(*name),
                "{name} in the request"
            );
        }
        // Nothing of the test runner's own environment leaks either.
        assert!(!helper_env.keys().any(|k| k.starts_with("CARGO_")));
        assert!(!helper_env.contains_key(OUT_ENV));

        // The helper's environment is the launch environment, nothing more
        // and nothing less, apart from what the OS adds to every process.
        let os_added = |name: &str| name == "__CF_USER_TEXT_ENCODING";
        let helper_env_without_os: BTreeMap<_, _> = helper_env
            .iter()
            .filter(|(k, _)| !os_added(k))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        assert_eq!(helper_env_without_os, sent.environment);
        assert_eq!(received, sent);

        // The standard user environment and the caller's own variables
        // still arrive.
        let uid = unsafe { libc::geteuid() };
        let account = super::super::launch_env::user_account(uid).unwrap();
        assert_eq!(helper_env["HOME"], account.home);
        assert_eq!(helper_env["USER"], account.name);
        assert_eq!(helper_env["LOGNAME"], account.name);
        assert_eq!(helper_env["PATH"], super::super::launch_env::STANDARD_PATH);
        assert_eq!(helper_env["CALLER_REQUESTED"], "kept");
    }

    #[test]
    fn helper_command_clears_the_inherited_environment() {
        let request = request_with_env(BTreeMap::from([("ONLY".to_owned(), "this".to_owned())]));
        let output = helper_command(Path::new("/usr/bin/env"), &[], &request)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let env = String::from_utf8(output.stdout).unwrap();
        let names: Vec<&str> = env
            .lines()
            .filter_map(|line| line.split_once('=').map(|(name, _)| name))
            .filter(|name| *name != "__CF_USER_TEXT_ENCODING")
            .collect();
        assert_eq!(names, vec!["ONLY"], "{env}");
    }

    #[test]
    fn reply_round_trips_every_error_kind() {
        let errors = [
            LaunchError::Cocoa("denied".to_owned()),
            LaunchError::NoApp,
            LaunchError::Timeout,
            LaunchError::BadUrl("x y".to_owned()),
            LaunchError::Helper("broken".to_owned()),
        ];
        for error in errors {
            let expected = error.to_string();
            let back = LaunchReply::from(&error).into_result().unwrap_err();
            assert_eq!(back.to_string(), expected);
        }
        assert_eq!(LaunchReply::Launched { pid: 42 }.into_result().unwrap(), 42);
        assert_eq!(LaunchReply::Launched { pid: -1 }.into_result().unwrap(), -1);
    }

    #[test]
    fn only_marked_lines_are_replies_and_the_last_one_wins() {
        let stdout = format!(
            "running 1 test\n{{\"result\":\"launched\",\"pid\":1}}\n{REPLY_MARKER}{}\nnoise\n{REPLY_MARKER}{}\n",
            r#"{"result":"launched","pid":7}"#,
            r#"{"result":"launched","pid":8}"#,
        );
        assert_eq!(parse_reply(&stdout), Some(LaunchReply::Launched { pid: 8 }));
        assert_eq!(parse_reply("{\"result\":\"launched\",\"pid\":1}"), None);
        assert_eq!(parse_reply(&format!("{REPLY_MARKER}not json")), None);
    }

    #[test]
    fn a_helper_that_never_replies_is_an_error_not_a_launch() {
        let request = request_with_env(BTreeMap::new());
        let error = launch_with_helper(Path::new("/usr/bin/true"), &[], &request).unwrap_err();
        assert!(matches!(error, LaunchError::Helper(_)), "{error:?}");
    }

    #[test]
    fn a_missing_helper_is_an_error() {
        let request = request_with_env(BTreeMap::new());
        let error =
            launch_with_helper(Path::new("/nonexistent/cua-driver"), &[], &request).unwrap_err();
        assert!(matches!(error, LaunchError::Helper(_)), "{error:?}");
    }

    #[test]
    fn malformed_requests_are_refused() {
        assert!(read_request(&mut "not json".as_bytes()).is_err());
        assert!(read_request(&mut "".as_bytes()).is_err());
        let request = request_with_env(BTreeMap::from([("A".to_owned(), "b".to_owned())]));
        let json = serde_json::to_vec(&request).unwrap();
        assert_eq!(read_request(&mut json.as_slice()).unwrap(), request);
    }

    // ── End to end through LaunchServices ─────────────────────────────────
    //
    // These start a real app, so they need a logged-in GUI session and are
    // ignored by default. Run them with
    // `cargo test -p platform-macos launch_helper -- --ignored --test-threads=1`.

    const PROBE_BUNDLE_ID: &str = "com.trycua.test.launch-env-probe";

    /// Build a background-only app whose executable writes its environment
    /// to `$PROBE_OUT` and exits.
    fn build_env_probe_app(dir: &Path) -> std::path::PathBuf {
        let app = dir.join("EnvProbe.app");
        let macos = app.join("Contents/MacOS");
        std::fs::create_dir_all(&macos).unwrap();
        let exe = macos.join("envprobe");
        std::fs::write(&exe, "#!/bin/sh\n/usr/bin/env > \"$PROBE_OUT.tmp\"\n/bin/mv \"$PROBE_OUT.tmp\" \"$PROBE_OUT\"\n")
            .unwrap();
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(
            app.join("Contents/Info.plist"),
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>{PROBE_BUNDLE_ID}</string>
<key>CFBundleExecutable</key><string>envprobe</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>LSUIElement</key><true/>
</dict></plist>
"#
            ),
        )
        .unwrap();
        app
    }

    /// Real helper role: the production helper entry point.
    #[test]
    fn real_helper_child() {
        if std::env::var(ROLE_ENV).as_deref() != Ok("real-helper") {
            return;
        }
        let code = run_launch_helper(&mut std::io::stdin().lock());
        assert_eq!(code, 0, "the helper launch failed");
    }

    /// "Driver" role for the end-to-end test. Holds the secrets, then
    /// launches the probe twice: once through the helper (the fix) and once
    /// by calling LaunchServices from this process (the old behaviour).
    #[test]
    fn e2e_driver_child() {
        if std::env::var(ROLE_ENV).as_deref() != Ok("e2e-driver") {
            return;
        }
        let app = std::env::var("PROBE_APP").unwrap();
        let fixed_out = std::env::var("PROBE_FIXED_OUT").unwrap();
        let old_out = std::env::var("PROBE_OLD_OUT").unwrap();
        let request = |out: &str, role: &str| LaunchRequest {
            app: app.clone(),
            urls: vec![],
            arguments: vec![],
            environment: launch_env_with(&[
                (ROLE_ENV, role),
                ("PROBE_OUT", out),
                ("CALLER_REQUESTED", "kept"),
            ]),
            creates_new_instance: true,
            apple_event_bundle_id: None,
        };

        let exe = test_exe();
        let pid = launch_with_helper(
            &exe,
            &child_test_args("apps::launch_helper::tests::real_helper_child"),
            &request(&fixed_out, "real-helper"),
        )
        .expect("launch through the helper");
        // The probe exits at once, so LaunchServices may already report -1.
        assert!(pid != 0);

        let pid = super::super::nsworkspace::open_in_this_process(&request(&old_out, "probe"))
            .expect("in-process launch");
        assert!(pid != 0);
    }

    fn read_probe(path: &Path) -> BTreeMap<String, String> {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !path.exists() {
            assert!(
                Instant::now() < deadline,
                "the probe app never wrote {path:?}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .filter_map(|line| line.split_once('='))
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect()
    }

    #[test]
    #[ignore = "launches a real app through LaunchServices; needs a GUI login session"]
    fn launched_app_never_receives_the_drivers_environment() {
        let dir = tempfile::tempdir().unwrap();
        let app = build_env_probe_app(dir.path());
        let fixed_out = dir.path().join("fixed.env");
        let old_out = dir.path().join("old.env");

        let output = Command::new(test_exe())
            .args(child_test_args(
                "apps::launch_helper::tests::e2e_driver_child",
            ))
            .env(ROLE_ENV, "e2e-driver")
            .env("PROBE_APP", &app)
            .env("PROBE_FIXED_OUT", &fixed_out)
            .env("PROBE_OLD_OUT", &old_out)
            .envs(SECRETS.iter().copied())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "driver child failed: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );

        // Control: called from the driver, LaunchServices hands the app the
        // driver's variables, so this test can see a leak when there is one.
        let old = read_probe(&old_out);
        for (name, value) in SECRETS {
            assert_eq!(
                old.get(*name).map(String::as_str),
                Some(*value),
                "control: {name}"
            );
        }

        // The fix: through the helper the app gets none of them.
        let fixed = read_probe(&fixed_out);
        for (name, value) in SECRETS {
            assert!(
                !fixed.contains_key(*name),
                "{name} reached the launched app"
            );
            assert!(
                fixed.values().all(|v| !v.contains(value)),
                "the value of {name} reached the launched app"
            );
        }
        for name in ["PROBE_APP", "PROBE_FIXED_OUT", "PROBE_OLD_OUT"] {
            assert!(!fixed.contains_key(name), "{name} reached the launched app");
        }
        assert!(!fixed.keys().any(|k| k.starts_with("CARGO_")));

        // The standard user environment and the caller's variables arrive.
        let uid = unsafe { libc::geteuid() };
        let account = super::super::launch_env::user_account(uid).unwrap();
        assert_eq!(fixed["HOME"], account.home);
        assert_eq!(fixed["USER"], account.name);
        assert_eq!(fixed["LOGNAME"], account.name);
        assert_eq!(fixed["PATH"], super::super::launch_env::STANDARD_PATH);
        assert_eq!(fixed["CALLER_REQUESTED"], "kept");
        assert_eq!(fixed["PROBE_OUT"], fixed_out.to_str().unwrap());
    }
}
