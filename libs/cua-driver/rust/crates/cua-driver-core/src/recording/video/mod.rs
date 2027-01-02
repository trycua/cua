// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Desktop video for a recording.
//!
//! - **macOS:** ScreenCaptureKit captures and encodes in process
//!   (`platform_macos::video_sckit`). It needs no ffmpeg and inherits the
//!   driver's own Screen Recording grant.
//! - **Windows, Linux X11, GNOME and portal desktops:** the platform's display
//!   capture, paced into ffmpeg by [`ffmpeg::record`].
//! - **Linux wlroots compositors:** `wf-recorder` (`platform_linux::video`).
//!
//! Platform tool registration installs the backend with [`set_video_backend`].
//! It is process-wide because a host can also record the desktop without a
//! tool registry, through [`start_video`].

pub mod ffmpeg;

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Instant;

/// Finalized metadata returned by [`VideoBackend::stop`], as `session.json`
/// records it.
#[derive(Debug, Clone)]
pub struct VideoMetadata {
    pub path: PathBuf,
    /// How much time the video covers.
    pub duration_ms: u64,
    /// Whether the backend finalized the mp4 cleanly (playable file).
    pub finalized: bool,
}

/// One active capture session. Owned by `RecordingSession` for the
/// session's lifetime; `stop()` consumes it and finalizes the file.
pub trait VideoBackend: Send {
    fn stop(self: Box<Self>) -> anyhow::Result<VideoMetadata>;

    /// Monotonic instant when video capture actually began (after any
    /// pre-spawn output discovery). `None` keeps the session's initial anchor.
    fn started_at(&self) -> Option<Instant> {
        None
    }
}

/// Starts recording the desktop into an mp4 at the given path, whose directory
/// exists.
pub type StartVideo = fn(&Path) -> anyhow::Result<Box<dyn VideoBackend>>;

static VIDEO_BACKEND: OnceLock<StartVideo> = OnceLock::new();

/// Register the platform's video backend. Idempotent: later calls are
/// ignored.
pub fn set_video_backend(start: StartVideo) {
    let _ = VIDEO_BACKEND.set(start);
}

/// Start a video capture using the registered backend. Returns an error
/// when no backend has been registered for this platform (treated by
/// `RecordingSession` as "video failed to start": the per-turn pipeline
/// keeps running).
pub fn start_video(output_path: &Path) -> anyhow::Result<Box<dyn VideoBackend>> {
    let start = VIDEO_BACKEND
        .get()
        .ok_or_else(|| anyhow::anyhow!("no video backend registered for this platform"))?;
    if let Some(parent) = output_path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| {
            anyhow::anyhow!(
                "failed to create recording output directory {}: {error}",
                parent.display()
            )
        })?;
    }
    start(output_path)
}
