// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Starts a separate browser on a profile the driver owns.

use super::cdp_ws::CdpConnection;
use super::endpoint::{active_port, ACTIVE_PORT};
use super::platform::{BrowserChild, BrowserPlatform};
use super::refusal::{BrowserRefusal, BrowserRefusalCode};
use serde::Deserialize;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const READY_TIMEOUT: Duration = Duration::from_secs(20);
const POLL: Duration = Duration::from_millis(20);

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum IsolatedProfile {
    /// Deleted when its browser ends.
    IsolatedNew,
    /// Kept, so a later launch can use it again.
    IsolatedNamed { name: String },
}

/// A running browser and the profile it uses.
pub(super) struct Launched {
    child: Option<Box<dyn BrowserChild>>,
    pub profile: PathBuf,
    temporary: bool,
}

impl Drop for Launched {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            child.close();
        }
        // Its last helpers may still be writing.
        for _ in 0..if self.temporary { 20 } else { 0 } {
            if std::fs::remove_dir_all(&self.profile).is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

fn failed(message: impl std::fmt::Display) -> BrowserRefusal {
    BrowserRefusal::route_unavailable(format!("could not start an isolated browser: {message}"))
}

fn profile_root() -> Option<PathBuf> {
    let set = |name| std::env::var_os(name).filter(|value| !value.is_empty());
    if let Some(root) = set("CUA_DRIVER_BROWSER_PROFILE_ROOT") {
        return Some(root.into());
    }
    #[cfg(windows)]
    return Some(PathBuf::from(set("LOCALAPPDATA")?).join("CuaDriver/BrowserProfiles"));
    #[cfg(target_os = "macos")]
    return Some(
        PathBuf::from(set("HOME")?).join("Library/Application Support/CuaDriver/BrowserProfiles"),
    );
    #[cfg(not(any(windows, target_os = "macos")))]
    return set("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| Some(PathBuf::from(set("HOME")?).join(".local/state")))
        .map(|state| state.join("cua-driver/browser-profiles"));
}

/// Whether `name` is a valid path-safe isolated profile identifier (1-64 ASCII
/// letters, digits, `'-'`, or `'_'`).
pub fn is_valid_isolated_profile_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

impl IsolatedProfile {
    /// The profile's directory, which may not exist yet.
    pub(super) fn path(&self) -> Result<PathBuf, BrowserRefusal> {
        let name = match self {
            Self::IsolatedNew => format!("isolated-{}", uuid::Uuid::new_v4()),
            Self::IsolatedNamed { name } => {
                if !is_valid_isolated_profile_name(name) {
                    return Err(failed(
                        "profile.name must be 1-64 ASCII letters, digits, '-' or '_'",
                    ));
                }
                name.clone()
            }
        };
        Ok(profile_root()
            .ok_or_else(|| failed("no home directory for its profile"))?
            .join(name))
    }
}

fn create_private(profile: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(profile)?;
    // Left by an earlier run, it would name an endpoint that is gone.
    match std::fs::remove_file(profile.join(ACTIVE_PORT)) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

fn command(executable: &Path, profile: &Path) -> Command {
    let mut command = Command::new(executable);
    command.arg("--remote-debugging-port=0");
    command.arg(format!("--user-data-dir={}", profile.display()));
    command.args([
        "--no-first-run",
        "--no-default-browser-check",
        "--disable-default-apps",
        "--disable-component-update",
    ]);
    // The profile holds no user data, so it never needs the user's keychain,
    // which would ask for a password.
    #[cfg(target_os = "macos")]
    command.arg("--use-mock-keychain");
    #[cfg(windows)]
    command.args(["--window-position=40,40", "--window-size=900,640"]);
    #[cfg(target_os = "linux")]
    {
        command.arg("--password-store=basic");
        let set = |name| std::env::var(name).is_ok_and(|value| !value.is_empty());
        let on = |name| std::env::var(name).is_ok_and(|value| value == "1");
        if set("WAYLAND_DISPLAY") && !set("DISPLAY") {
            command.arg("--ozone-platform=wayland");
        }
        // Container images whose own boundary replaces Chromium's sandbox
        // set these.
        if on("CUA_DRIVER_BROWSER_NO_SANDBOX") || on("CUA_E2E_BROWSER_NO_SANDBOX") {
            command.arg("--no-sandbox");
        } else if on("CUA_DRIVER_BROWSER_NO_SECCOMP_SANDBOX") {
            command.arg("--disable-seccomp-filter-sandbox");
        }
    }
    let stderr = match std::env::var_os("CUA_E2E_BROWSER_STDERR") {
        Some(_) => Stdio::inherit(),
        None => Stdio::null(),
    };
    command
        .arg("about:blank")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(stderr);
    command
}

/// Start `executable` on `profile` and connect to it.
pub(super) async fn launch(
    platform: &dyn BrowserPlatform,
    executable: &Path,
    profile: PathBuf,
    temporary: bool,
) -> Result<(Launched, i64, CdpConnection, String), BrowserRefusal> {
    create_private(&profile).map_err(failed)?;
    let mut browser = Launched {
        child: None,
        profile,
        temporary,
    };
    let command = command(executable, &browser.profile);
    let child = browser
        .child
        .insert(platform.launch(command).map_err(failed)?);
    let deadline = Instant::now() + READY_TIMEOUT;
    let url = loop {
        if let Some((_, url)) = active_port(&browser.profile) {
            break url;
        }
        if let Some(failure) = child.failure() {
            return Err(failed(format!(
                "it exited early ({failure}). A named profile that is already open in another \
                 browser does this"
            )));
        }
        if Instant::now() >= deadline {
            return Err(BrowserRefusal::new(
                BrowserRefusalCode::BrowserRequiresSetup,
                format!(
                    "the isolated browser opened no DevTools endpoint within {READY_TIMEOUT:?}"
                ),
            )
            .with_detail(json!({"reason":"isolated_browser_not_ready"})));
        }
        tokio::time::sleep(POLL).await;
    };
    let connection = CdpConnection::connect(&url).await.map_err(failed)?;
    let processes = connection
        .call(None, "SystemInfo.getProcessInfo", json!({}))
        .await
        .map_err(failed)?;
    let pid = processes["processInfo"]
        .as_array()
        .and_then(|all| all.iter().find(|process| process["type"] == "browser"))
        .and_then(|process| process["id"].as_i64())
        .ok_or_else(|| failed("it reported no pid"))?;
    child.ran_as(pid);
    Ok((browser, pid, connection, url))
}
