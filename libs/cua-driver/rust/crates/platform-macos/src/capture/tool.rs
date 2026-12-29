// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `/usr/sbin/screencapture`, for what ScreenCaptureKit can't capture.
//!
//! It always runs from `/usr/sbin`, never through `PATH`. It is a separate
//! Apple tool entitled to record audio whose privacy access macOS judges
//! against the host app, so it can raise prompts the in-process path never
//! does, and it writes the window to a temporary PNG the host's user can read
//! (#5938). `CUA_DRIVER_DISABLE_SCREENCAPTURE=1` keeps the driver from
//! starting it at all; a driver that a host owns keeps it off unless the host
//! sets the variable to `0`.

use super::{Miss, RgbaFrame};
use cua_driver_core::{os::AttemptOutcome, process::wait_or_kill};
use std::{
    ffi::OsStr,
    fs::{self, DirBuilder, File},
    io::Read as _,
    os::unix::fs::DirBuilderExt as _,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

const TOOL: &str = "/usr/sbin/screencapture";
pub(super) const DISABLE_ENV: &str = "CUA_DRIVER_DISABLE_SCREENCAPTURE";
const MAX_STDERR_BYTES: u64 = 16 * 1024;
/// Paces the wait only where the OS cannot report the exit.
const EXIT_POLL: Duration = Duration::from_millis(10);

fn disabled_by(value: Option<&OsStr>, host_owned: bool) -> bool {
    match value.and_then(OsStr::to_str) {
        Some("1") => true,
        Some("0") => false,
        // A host cannot always pass the variable (an SDK whose environment
        // allowlist predates it drops it), and the tool's prompts and files
        // land under the host's identity.
        _ => host_owned,
    }
}

pub(super) fn disabled() -> bool {
    let value = std::env::var_os(DISABLE_ENV);
    disabled_by(value.as_deref(), cua_driver_core::host_owned_runtime())
}

/// A directory only this user can read, removed with what is in it.
struct PrivateDir(PathBuf);

impl PrivateDir {
    fn new() -> std::io::Result<Self> {
        let unique = uuid::Uuid::new_v4();
        let name = format!("cua-driver-rs-capture-{}-{unique}", std::process::id());
        let path = std::env::temp_dir().join(name);
        DirBuilder::new().mode(0o700).create(&path)?;
        Ok(Self(path))
    }
}

impl Drop for PrivateDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Run `command` until it exits or `deadline` passes, which kills it. It says
/// why it failed on stderr.
fn run(command: &mut Command, stderr: &Path, deadline: Instant) -> Result<(), Miss> {
    let started = Instant::now();
    let io = |error: std::io::Error| Miss::error(error);
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(File::create(stderr).map_err(io)?)
        .spawn()
        .map_err(io)?;
    let Some(status) = wait_or_kill(&mut child, deadline, EXIT_POLL).map_err(io)? else {
        let ms = started.elapsed().as_millis();
        let detail = format!("screencapture timed out after {ms} ms");
        return Err(Miss::new(AttemptOutcome::Timeout, detail));
    };
    if status.success() {
        return Ok(());
    }
    let mut said = Vec::new();
    if let Ok(file) = File::open(stderr) {
        let _ = file.take(MAX_STDERR_BYTES).read_to_end(&mut said);
    }
    let said = String::from_utf8_lossy(&said);
    let detail = format!("screencapture failed with {status}: {}", said.trim());
    Err(Miss::error(detail.trim_end_matches(": ")))
}

pub(super) enum Target {
    Window(u32),
    Display(core_graphics::display::CGDirectDisplayID),
}

pub(super) fn capture(target: Target, deadline: Instant) -> Result<RgbaFrame, Miss> {
    if disabled() {
        return Err(off());
    }
    let dir = PrivateDir::new().map_err(Miss::error)?;
    let image = dir.0.join("image.png");
    let mut command = Command::new(TOOL);
    command.arg("-x"); // no sound
    match target {
        Target::Window(id) => {
            command.args(["-o", "-l", &id.to_string()]);
        }
        Target::Display(id) if id == super::displays::main_id() => {
            command.arg("-m");
        }
        Target::Display(id) => {
            // -D takes an ordinal, not a CGDirectDisplayID. Use the selected
            // display's global point rectangle, including signed origins.
            let frame = super::displays::bounds(id);
            command.arg(format!(
                "-R{},{},{},{}",
                frame.x, frame.y, frame.width, frame.height
            ));
        }
    }
    run(command.arg(&image), &dir.0.join("stderr.txt"), deadline)?;
    let png = fs::read(&image).map_err(Miss::error)?;
    if png.is_empty() {
        let detail = "screencapture produced empty output";
        return Err(Miss::new(AttemptOutcome::Empty, detail));
    }
    RgbaFrame::from_png(&png).map_err(Miss::error)
}

pub(super) fn off() -> Miss {
    let detail = format!(
        "screencapture is off for this driver (embedded hosts by default, or {DISABLE_ENV}=1)"
    );
    Miss::new(AttemptOutcome::Disabled, detail)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_host_decides_whether_the_tool_runs_and_its_silence_keeps_it_off() {
        for (value, standalone, owned) in [
            (None, false, true),
            (Some(""), false, true),
            (Some("true"), false, true),
            (Some("0"), false, false),
            (Some("1"), true, true),
        ] {
            let value = value.map(OsStr::new);
            assert_eq!(disabled_by(value, false), standalone, "{value:?}");
            assert_eq!(disabled_by(value, true), owned, "{value:?}");
        }
    }

    #[test]
    fn a_command_is_killed_at_its_deadline_and_says_why_it_failed() {
        let dir = PrivateDir::new().unwrap();
        let stderr = dir.0.join("stderr.txt");
        let sh = |script: &str, limit| {
            let deadline = Instant::now() + limit;
            run(
                Command::new("/bin/sh").args(["-c", script]),
                &stderr,
                deadline,
            )
        };
        let soon = Duration::from_secs(10);
        assert!(sh("exit 0", soon).is_ok());
        let failed = sh("echo no window >&2; exit 3", soon).unwrap_err();
        assert_eq!(failed.outcome, AttemptOutcome::Error);
        assert!(failed.detail.ends_with("3: no window"), "{}", failed.detail);

        let started = Instant::now();
        let late = sh("sleep 30", Duration::from_millis(50)).unwrap_err();
        assert_eq!(late.outcome, AttemptOutcome::Timeout);
        assert!(started.elapsed() < soon);
        let path = dir.0.clone();
        drop(dir);
        assert!(!path.exists());
    }
}
