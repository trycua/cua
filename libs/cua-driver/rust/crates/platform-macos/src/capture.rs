// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Window / display screenshot capture for macOS.
//!
//! ## Window capture (primary: ScreenCaptureKit)
//!
//! Single-frame window capture prefers native ScreenCaptureKit via
//! `SCScreenshotManager::capture_image` with a desktop-independent window
//! filter, then encodes PNG in memory. No subprocess, temp file, or base64
//! on the native success path.
//!
//! A process-local bounded warm cache (TTL 15 s, capacity 32) reuses
//! `SCContentFilter` + `SCStreamConfiguration` plans across rapid captures of
//! the same window id so warm hits skip `SCShareableContent::get` and plan
//! construction. This is not a persistent `SCStream` or frame cache.
//!
//! Sources:
//! - https://developer.apple.com/documentation/screencapturekit/scscreenshotmanager
//! - https://developer.apple.com/documentation/screencapturekit/sccontentfilter/init(desktopindependentwindow:)
//! - https://docs.rs/screencapturekit/6.0.1/screencapturekit/
//!
//! Compatibility fallback: `screencapture -l <windowID> -x -o <file>` when
//! the native path errors or returns empty bytes.
//!
//! `screencapture` always runs from `/usr/sbin`, never through `PATH`. It
//! is a separate Apple tool entitled to record audio whose privacy access
//! macOS judges against the host app, so it can raise prompts the in-process
//! path never does, and it writes the window to a temporary PNG the host's
//! user can read (#5938). `CUA_DRIVER_DISABLE_SCREENCAPTURE=1` keeps the
//! driver from starting it at all; an embedded driver (`--embedded`) keeps it
//! off unless the host sets the variable to `0`.
//!
//! ## Windows on another Space (CUA-1351)
//!
//! ScreenCaptureKit and `screencapture -l` return no content for a window
//! that sits on a Space the user is not looking at (another desktop or a
//! full-screen Space). For those windows the private SkyLight call
//! `SLSHWCaptureWindowList` reads the window's backing store directly, without
//! switching Spaces, ordering windows or activating anything. It is used first
//! only when WindowServer says the window is off the current Space, and last
//! when every public path failed. A missing symbol or a fully transparent
//! image counts as a failure.
//!
//! ## Display capture
//!
//! `screencapture -x <file>` captures the full main display. The agent-facing
//! desktop capture instead uses a ScreenCaptureKit display filter that leaves
//! the Driver's cursor overlay window out
//! ([`screenshot_display_bytes_excluding_overlay`]); `screencapture` remains
//! its fallback and reports that it could not exclude the overlay. With
//! `screencapture` disabled, every display capture, recording snapshots
//! included, goes through ScreenCaptureKit with nothing excluded, the same
//! image `screencapture -x` takes.
//!
//! Full-display ScreenCaptureKit captures reuse a single-slot process-local
//! `SCDisplay` and optional excluded overlay `SCWindow` cache (TTL 15 s) keyed
//! by live main display ID, bounds, pixel dimensions, backing scale, and
//! excluded overlay window ID so repeated captures skip redundant
//! `SCShareableContent::get` IPC calls. Before reusing a cached overlay
//! `SCWindow`, the window's owner PID is verified against the current process.
//! Any display or overlay change, consent refusal, display-wake failure,
//! timeout, or capture failure evicts the cached handles (dropped outside the
//! cache mutex inside an autorelease pool), and a failed cached capture retries
//! once with a fresh fetch within the remaining capture deadline.

mod frame_status;
pub(crate) use frame_status::frame_status;
pub mod live;

pub use cua_driver_core::image_utils::{CapturedImage, RgbaFrame};
use objc2::rc::autoreleasepool;
use std::collections::HashMap;
use std::hash::Hash;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Bounded TTL map keyed by insertion time. Std-only; used for the warm SCK
/// window filter/config cache and unit-tested independently of ScreenCaptureKit.
struct TimedCache<K, V> {
    ttl: Duration,
    capacity: usize,
    next_seq: u64,
    map: HashMap<K, TimedCacheEntry<V>>,
}

struct TimedCacheEntry<V> {
    value: V,
    inserted_at: Instant,
    /// Monotonic insertion sequence for oldest-first eviction (stable ties).
    seq: u64,
}

impl<K, V> TimedCache<K, V>
where
    K: Eq + Hash + Clone,
{
    fn new(ttl: Duration, capacity: usize) -> Self {
        Self {
            ttl,
            capacity,
            next_seq: 0,
            map: HashMap::new(),
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.map.len()
    }

    /// Insert or replace `key`. Capacity 0 stores nothing. At capacity, a new
    /// key evicts the oldest insertion. Replacing an existing key refreshes
    /// its timestamp and insertion order.
    fn insert_at(&mut self, key: K, value: V, now: Instant) {
        if self.capacity == 0 {
            return;
        }

        // Do not let expired entries occupy capacity merely because their
        // individual keys have not been queried again.
        self.map.retain(|_, entry| {
            now.checked_duration_since(entry.inserted_at)
                .unwrap_or(Duration::ZERO)
                < self.ttl
        });

        if self.map.contains_key(&key) {
            let seq = self.alloc_seq();
            // Key present: refresh value, timestamp, and insertion order.
            let entry = self.map.get_mut(&key).expect("contains_key just true");
            entry.value = value;
            entry.inserted_at = now;
            entry.seq = seq;
            return;
        }

        while self.map.len() >= self.capacity {
            let oldest_key = self
                .map
                .iter()
                .min_by_key(|(_, entry)| entry.seq)
                .map(|(k, _)| k.clone());
            match oldest_key {
                Some(k) => {
                    self.map.remove(&k);
                }
                None => break,
            }
        }

        let seq = self.alloc_seq();
        self.map.insert(
            key,
            TimedCacheEntry {
                value,
                inserted_at: now,
                seq,
            },
        );
    }

    /// Clone a fresh value for `key`. Removes the entry when its age is
    /// greater than or equal to TTL. If `now` is earlier than insertion, age is
    /// treated as zero (still fresh).
    fn get_cloned_at(&mut self, key: &K, now: Instant) -> Option<V>
    where
        V: Clone,
    {
        let expired = {
            let entry = self.map.get(key)?;
            let age = now
                .checked_duration_since(entry.inserted_at)
                .unwrap_or(Duration::ZERO);
            age >= self.ttl
        };

        if expired {
            self.map.remove(key);
            None
        } else {
            self.map.get(key).map(|entry| entry.value.clone())
        }
    }

    /// Remove `key` only when `pred` accepts the stored value. Used to drop a
    /// stale plan without clobbering a concurrently refreshed entry.
    fn remove_if<F>(&mut self, key: &K, pred: F) -> bool
    where
        F: FnOnce(&V) -> bool,
    {
        let should_remove = match self.map.get(key) {
            Some(entry) => pred(&entry.value),
            None => return false,
        };
        if should_remove {
            self.map.remove(key);
            true
        } else {
            false
        }
    }

    /// Remove and return all cached values so callers can release them outside
    /// any enclosing mutex (and inside an autorelease pool when needed).
    fn clear(&mut self) -> Vec<V> {
        self.map.drain().map(|(_, entry)| entry.value).collect()
    }

    fn alloc_seq(&mut self) -> u64 {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);
        seq
    }
}

struct SecureCapturePath {
    directory: std::path::PathBuf,
    file: std::path::PathBuf,
    stderr_file: std::path::PathBuf,
}

impl SecureCapturePath {
    fn new(file_name: &str) -> anyhow::Result<Self> {
        use std::os::unix::fs::DirBuilderExt;

        let directory = std::env::temp_dir().join(format!(
            "cua-driver-rs-capture-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::DirBuilder::new().mode(0o700).create(&directory)?;
        let file = directory.join(file_name);
        let stderr_file = directory.join("stderr.txt");
        Ok(Self {
            directory,
            file,
            stderr_file,
        })
    }
}

impl Drop for SecureCapturePath {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.file);
        let _ = std::fs::remove_file(&self.stderr_file);
        let _ = std::fs::remove_dir(&self.directory);
    }
}

const SUBPROCESS_POLL_INTERVAL: Duration = Duration::from_millis(10);
const MAX_CAPTURED_STDERR_BYTES: u64 = 16 * 1024;

/// Backend attempted while capturing a window screenshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureBackend {
    Screencapturekit,
    Screencapture,
    Skylight,
    Consent,
}

impl CaptureBackend {
    const fn label(self) -> &'static str {
        match self {
            Self::Screencapturekit => "native",
            Self::Screencapture => "shell fallback",
            Self::Skylight => "SkyLight capture",
            Self::Consent => "direct-capture consent",
        }
    }
}

/// Result of one backend attempt inside a bounded window capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureAttemptOutcome {
    Ok,
    Timeout,
    Error,
    Empty,
    Busy,
    Disabled,
    SkippedBudget,
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// Per-backend timing entry recorded for `get_window_state` observability.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct CaptureAttempt {
    pub backend: CaptureBackend,
    pub ms: u64,
    pub outcome: CaptureAttemptOutcome,
    #[serde(skip_serializing_if = "is_false")]
    pub retake: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Full outcome of a deadline-bounded window screenshot attempt.
#[derive(Debug)]
pub struct WindowCaptureOutcome {
    pub result: anyhow::Result<CapturedImage>,
    pub backend: Option<CaptureBackend>,
    pub timed_out: bool,
    pub elapsed_ms: u64,
    pub attempts: Vec<CaptureAttempt>,
}

struct BackendAttemptError {
    outcome: CaptureAttemptOutcome,
    error: anyhow::Error,
}

fn elapsed_ms_at(started: Instant, now: Instant) -> u64 {
    now.saturating_duration_since(started)
        .as_millis()
        .min(u128::from(u64::MAX)) as u64
}

fn elapsed_ms(started: Instant) -> u64 {
    elapsed_ms_at(started, Instant::now())
}

fn remaining_budget_at(deadline: Instant, now: Instant) -> Option<Duration> {
    deadline
        .checked_duration_since(now)
        .filter(|remaining| !remaining.is_zero())
}

pub(crate) fn remaining_budget(deadline: Instant) -> Option<Duration> {
    remaining_budget_at(deadline, Instant::now())
}

#[derive(Debug)]
enum SubprocessError {
    TimedOut { elapsed: Duration },
    Io(anyhow::Error),
}

/// Spawn `command` with stdin/stdout discarded and stderr redirected to
/// `stderr_path`, wait until it exits or `deadline` passes, and on timeout
/// kill and reap that exact child handle (`Child::kill` + `Child::wait`).
fn run_command_with_deadline(
    command: &mut Command,
    stderr_path: &std::path::Path,
    deadline: Instant,
) -> Result<std::process::ExitStatus, SubprocessError> {
    use std::process::Stdio;

    let started = Instant::now();
    if remaining_budget(deadline).is_none() {
        return Err(SubprocessError::TimedOut {
            elapsed: Duration::ZERO,
        });
    }
    let stderr = std::fs::File::create(stderr_path)
        .map_err(|error| SubprocessError::Io(anyhow::Error::from(error)))?;
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr))
        .spawn()
        .map_err(|error| SubprocessError::Io(anyhow::Error::from(error)))?;

    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) => {}
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(SubprocessError::Io(anyhow::Error::from(error)));
            }
        }
        let Some(remaining) = remaining_budget(deadline) else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(SubprocessError::TimedOut {
                elapsed: started.elapsed(),
            });
        };
        std::thread::sleep(remaining.min(SUBPROCESS_POLL_INTERVAL));
    }
}

fn read_trimmed_stderr(path: &std::path::Path) -> String {
    use std::io::Read as _;

    let Ok(file) = std::fs::File::open(path) else {
        return String::new();
    };
    let mut buf = Vec::new();
    let _ = file.take(MAX_CAPTURED_STDERR_BYTES).read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).trim().to_owned()
}

/// Shell compatibility path: `screencapture -l <id> -x -o <tmp.png>`, bounded
/// by `deadline`. On expiry the spawned child is killed and reaped via its
/// handle before returning.
fn screenshot_window_bytes_shell_within(
    window_id: u32,
    deadline: Instant,
) -> Result<CapturedImage, BackendAttemptError> {
    if screencapture_disabled() {
        return Err(BackendAttemptError {
            outcome: CaptureAttemptOutcome::Disabled,
            error: screencapture_command(true).expect_err("disabled returns error"),
        });
    }
    let capture = SecureCapturePath::new("window.png").map_err(|error| BackendAttemptError {
        outcome: CaptureAttemptOutcome::Error,
        error,
    })?;
    let tmp_path = capture.file.to_string_lossy().into_owned();
    let mut command = screencapture_command(false).map_err(|error| BackendAttemptError {
        outcome: CaptureAttemptOutcome::Error,
        error,
    })?;
    command.args([
        "-l",
        &window_id.to_string(),
        "-x", // no sound
        "-o", // no shadow
        &tmp_path,
    ]);

    let status = run_command_with_deadline(&mut command, &capture.stderr_file, deadline).map_err(
        |error| match error {
            SubprocessError::TimedOut { elapsed } => BackendAttemptError {
                outcome: CaptureAttemptOutcome::Timeout,
                error: anyhow::anyhow!(
                    "screencapture timed out after {} ms for window {window_id}",
                    elapsed.as_millis()
                ),
            },
            SubprocessError::Io(error) => BackendAttemptError {
                outcome: CaptureAttemptOutcome::Error,
                error,
            },
        },
    )?;

    if !status.success() {
        let stderr = read_trimmed_stderr(&capture.stderr_file);
        let error = if stderr.is_empty() {
            anyhow::anyhow!("screencapture failed for window {window_id} with status {status}")
        } else {
            anyhow::anyhow!(
                "screencapture failed for window {window_id} with status {status}: {stderr}"
            )
        };
        return Err(BackendAttemptError {
            outcome: CaptureAttemptOutcome::Error,
            error,
        });
    }

    let bytes = std::fs::read(&capture.file).map_err(|error| BackendAttemptError {
        outcome: CaptureAttemptOutcome::Error,
        error: anyhow::Error::from(error),
    })?;

    if bytes.is_empty() {
        return Err(BackendAttemptError {
            outcome: CaptureAttemptOutcome::Empty,
            error: anyhow::anyhow!("screencapture produced empty output for window {window_id}"),
        });
    }
    Ok(CapturedImage::Png(bytes))
}

/// Hard ceiling on capture dimensions to avoid unbounded allocations.
const MAX_CAPTURE_DIM: u32 = 16384;

fn content_rect_usable(rect: screencapturekit::cg::CGRect) -> bool {
    let w = rect.size.width;
    let h = rect.size.height;
    w.is_finite() && h.is_finite() && w > 0.0 && h > 0.0
}

/// Round a positive finite pixel extent into `1..=MAX_CAPTURE_DIM` as `u32`.
fn rounded_pixel_dim(value: f64, label: &str) -> anyhow::Result<u32> {
    if !value.is_finite() || value <= 0.0 {
        anyhow::bail!("invalid capture {label}: {value}");
    }
    let rounded = value.round();
    if !(rounded.is_finite()) || rounded < 1.0 || rounded > f64::from(MAX_CAPTURE_DIM) {
        anyhow::bail!("capture {label} {rounded} out of allowed range 1..={MAX_CAPTURE_DIM}");
    }
    // After the range check the value fits in u32.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let dim = rounded as u32;
    if dim == 0 || dim > MAX_CAPTURE_DIM {
        anyhow::bail!("capture {label} {dim} out of allowed range 1..={MAX_CAPTURE_DIM}");
    }
    Ok(dim)
}

fn checked_image_dim(value: usize, label: &str) -> anyhow::Result<u32> {
    if value == 0 || value > MAX_CAPTURE_DIM as usize {
        anyhow::bail!("{label} {value} out of allowed range 1..={MAX_CAPTURE_DIM}");
    }
    u32::try_from(value).map_err(|_| anyhow::anyhow!("{label} {value} does not fit u32"))
}

/// Explicit capture mode for [`WindowCapturePlan`].
///
/// One-shot screenshots may crop a single-window display filter to avoid
/// ScreenCaptureKit shrinking attached sheets and modal child windows
/// (trycua/cua#9254). Persistent live streams discard `source_rect` and build
/// their own bounded watch configuration, so they must always use a
/// `desktopIndependentWindow:` filter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum WindowCaptureMode {
    Snapshot,
    LiveStream,
}

impl WindowCaptureMode {
    const fn allows_display_crop(self) -> bool {
        matches!(self, Self::Snapshot)
    }
}

/// Exact bit representation of a `CGRect` (with `-0.0` canonicalized to `+0.0`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RectBits {
    x: u64,
    y: u64,
    width: u64,
    height: u64,
}

impl RectBits {
    fn from_cg_rect(rect: screencapturekit::cg::CGRect) -> Self {
        Self {
            x: f64_bits(rect.origin.x),
            y: f64_bits(rect.origin.y),
            width: f64_bits(rect.size.width),
            height: f64_bits(rect.size.height),
        }
    }
}

fn f64_bits(value: f64) -> u64 {
    if value == 0.0 {
        0.0_f64.to_bits()
    } else {
        value.to_bits()
    }
}

/// Canonical bit-exact encoding of a positive finite `f32` point-to-pixel scale
/// (`0` when unavailable or non-positive/non-finite). Positive finite IEEE-754
/// values preserve numeric ordering under `u32` comparison.
fn scale_to_bits(scale: f32) -> u32 {
    if scale.is_finite() && scale > 0.0 {
        scale.to_bits()
    } else {
        0
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct DisplayCandidate {
    display_id: u32,
    frame: screencapturekit::cg::CGRect,
    scale_bits: u32,
    /// True when `CGDisplayMirrorsDisplay` reports this display as a mirror
    /// destination rather than a source.
    is_mirrored: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WindowDisplayBinding {
    display_id: Option<u32>,
    display_frame: Option<RectBits>,
    point_pixel_scale: u32,
}

/// Owned ScreenCaptureKit filter + stream config for one window id and mode.
struct WindowCapturePlan {
    verified_snapshot: AtomicBool,
    filter: screencapturekit::prelude::SCContentFilter,
    config: screencapturekit::prelude::SCStreamConfiguration,
    identity: WindowCaptureIdentity,
    uses_display_crop: bool,
}

/// Cheap WindowServer fingerprint used to reject a cached filter after a
/// resize/move, owner change, layer change, visibility change, display
/// rearrangement, scale change, or CGWindowID reuse. Float fields are kept as
/// their exact bit patterns because both CGWindowList and ScreenCaptureKit
/// report the same WindowServer frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WindowCaptureIdentity {
    mode: WindowCaptureMode,
    pid: i32,
    layer: i32,
    is_on_screen: bool,
    x: u64,
    y: u64,
    width: u64,
    height: u64,
    display_id: Option<u32>,
    display_frame: Option<RectBits>,
    point_pixel_scale: u32,
}

impl WindowCaptureIdentity {
    fn new(
        mode: WindowCaptureMode,
        pid: i32,
        layer: i32,
        is_on_screen: bool,
        frame: screencapturekit::cg::CGRect,
        display: WindowDisplayBinding,
    ) -> Self {
        Self {
            mode,
            pid,
            layer,
            is_on_screen,
            x: f64_bits(frame.origin.x),
            y: f64_bits(frame.origin.y),
            width: f64_bits(frame.size.width),
            height: f64_bits(frame.size.height),
            display_id: display.display_id,
            display_frame: display.display_frame,
            point_pixel_scale: display.point_pixel_scale,
        }
    }
}

fn current_main_display_id() -> u32 {
    // SAFETY: CGMainDisplayID takes no arguments and only reads WindowServer state.
    unsafe { core_graphics::display::CGMainDisplayID() }
}

fn display_point_pixel_scale(display: &core_graphics::display::CGDisplay) -> f32 {
    known_display_scale(display).unwrap_or(1.0)
}

/// The display mode's pixels per point, or `None` when WindowServer does not
/// report a usable mode.
fn known_display_scale(display: &core_graphics::display::CGDisplay) -> Option<f32> {
    let mode = display.display_mode()?;
    let point_width = mode.width();
    let pixel_width = mode.pixel_width();
    if point_width == 0 || pixel_width == 0 {
        return None;
    }
    #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
    let ratio = (pixel_width as f64 / point_width as f64) as f32;
    (ratio.is_finite() && ratio > 0.0).then_some(ratio)
}

fn display_candidate_from_id_and_frame(
    display_id: u32,
    frame: screencapturekit::cg::CGRect,
) -> DisplayCandidate {
    use core_graphics::display::CGDisplay;

    let display = CGDisplay::new(display_id);
    DisplayCandidate {
        display_id,
        frame,
        scale_bits: scale_to_bits(display_point_pixel_scale(&display)),
        is_mirrored: display.mirrors_display() != 0,
    }
}

fn active_display_candidates() -> Vec<DisplayCandidate> {
    use core_graphics::display::CGDisplay;

    let Ok(ids) = CGDisplay::active_displays() else {
        return Vec::new();
    };
    ids.into_iter()
        .map(|display_id| {
            let bounds = CGDisplay::new(display_id).bounds();
            display_candidate_from_id_and_frame(
                display_id,
                screencapturekit::cg::CGRect::new(
                    bounds.origin.x,
                    bounds.origin.y,
                    bounds.size.width,
                    bounds.size.height,
                ),
            )
        })
        .collect()
}

fn current_window_capture_identity(
    window_id: u32,
    mode: WindowCaptureMode,
) -> anyhow::Result<WindowCaptureIdentity> {
    let info = crate::windows::describe_window(window_id)
        .ok_or_else(|| anyhow::anyhow!("WindowServer no longer lists window id {window_id}"))?;
    Ok(window_capture_identity(&info, mode))
}

fn window_capture_identity(
    info: &crate::windows::WindowDescription,
    mode: WindowCaptureMode,
) -> WindowCaptureIdentity {
    let frame = screencapturekit::cg::CGRect::new(
        info.bounds.x,
        info.bounds.y,
        info.bounds.width,
        info.bounds.height,
    );
    let candidates = active_display_candidates();
    let display = window_display_binding(
        mode,
        info.is_on_screen,
        frame,
        &candidates,
        current_main_display_id(),
    );
    WindowCaptureIdentity::new(
        mode,
        info.pid,
        info.layer,
        info.is_on_screen,
        frame,
        display,
    )
}

/// Pixels per point of the display a window is on.
pub(crate) fn window_display_scale(info: &crate::windows::WindowDescription) -> f64 {
    let identity = window_capture_identity(info, WindowCaptureMode::Snapshot);
    f64::from(f32::from_bits(identity.point_pixel_scale))
}

/// A capture plan can supply dimensions for a foreground pointer action
/// only while the entire live identity still matches. No screen read, AX
/// query or second window lookup on a warm hit.
pub(crate) fn cached_window_dimensions(
    info: &crate::windows::WindowDescription,
) -> Option<(u32, u32)> {
    let mode = WindowCaptureMode::Snapshot;
    let plan = lock_window_plan_cache().get_cloned_at(&(info.window_id, mode), Instant::now())?;
    (plan.identity == window_capture_identity(info, mode))
        .then(|| (plan.config.width(), plan.config.height()))
}

const WINDOW_PLAN_CACHE_TTL: Duration = Duration::from_secs(15);
const WINDOW_PLAN_CACHE_CAPACITY: usize = 32;
/// Default unified wall-clock deadline covering the entire window screenshot
/// attempt across all backends (ScreenCaptureKit, `screencapture`, SkyLight).
pub const DEFAULT_WINDOW_CAPTURE_TIMEOUT: Duration =
    Duration::from_millis(cua_driver_core::tool_schema::CAPTURE_TIMEOUT_MS_DEFAULT);

/// Permit at most one ScreenCaptureKit worker. If an Apple completion callback
/// never fires, the timed-out worker keeps this permit, and every later request
/// goes straight to the compatibility fallback instead of leaking more
/// blocked threads. The refusal says whether the holder is a live capture or a
/// worker its caller already gave up on.
struct NativeCaptureGate {
    tickets: AtomicU64,
    state: Mutex<NativeCaptureState>,
}

/// `ticket` identifies one permit, so a caller that times out after its worker
/// released the gate cannot mark a newer caller's permit as stalled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NativeCaptureState {
    Idle,
    InFlight { ticket: u64 },
    Stalled { ticket: u64, since: Instant },
}

impl NativeCaptureGate {
    const fn new() -> Self {
        Self {
            tickets: AtomicU64::new(0),
            state: Mutex::new(NativeCaptureState::Idle),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, NativeCaptureState> {
        self.state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    /// On refusal, returns the state that holds the gate.
    fn try_acquire(&'static self) -> Result<NativeCapturePermit, NativeCaptureState> {
        let mut state = self.lock();
        match *state {
            NativeCaptureState::Idle => {
                let ticket = self.tickets.fetch_add(1, Ordering::Relaxed);
                *state = NativeCaptureState::InFlight { ticket };
                Ok(NativeCapturePermit { gate: self, ticket })
            }
            held => Err(held),
        }
    }

    fn mark_stalled(&self, ticket: u64) {
        let mut state = self.lock();
        if *state == (NativeCaptureState::InFlight { ticket }) {
            *state = NativeCaptureState::Stalled {
                ticket,
                since: Instant::now(),
            };
        }
    }
}

struct NativeCapturePermit {
    gate: &'static NativeCaptureGate,
    ticket: u64,
}

impl Drop for NativeCapturePermit {
    fn drop(&mut self) {
        *self.gate.lock() = NativeCaptureState::Idle;
    }
}

fn native_capture_gate() -> &'static NativeCaptureGate {
    static GATE: NativeCaptureGate = NativeCaptureGate::new();
    &GATE
}

/// Dedicated single-slot worker for `SLSHWCaptureWindowList`, keeping a blocked
/// WindowServer capture from leaking extra threads or blocking ScreenCaptureKit.
fn skylight_capture_gate() -> &'static NativeCaptureGate {
    static GATE: NativeCaptureGate = NativeCaptureGate::new();
    &GATE
}

#[derive(Debug)]
enum NativeWorkerError {
    Stalled(String),
    Busy(String),
    TimedOut(String),
    Failed(anyhow::Error),
}

impl NativeWorkerError {
    fn into_anyhow(self) -> anyhow::Error {
        match self {
            Self::Stalled(msg) | Self::Busy(msg) | Self::TimedOut(msg) => anyhow::anyhow!(msg),
            Self::Failed(error) => error,
        }
    }

    fn outcome(&self) -> CaptureAttemptOutcome {
        match self {
            Self::Stalled(_) | Self::Busy(_) => CaptureAttemptOutcome::Busy,
            Self::TimedOut(_) => CaptureAttemptOutcome::Timeout,
            Self::Failed(_) => CaptureAttemptOutcome::Error,
        }
    }
}

fn run_bounded_worker<T, F>(
    gate: &'static NativeCaptureGate,
    thread_name: &str,
    backend_label: &str,
    timeout: Duration,
    work: F,
) -> Result<T, NativeWorkerError>
where
    T: Send + 'static,
    F: FnOnce() -> anyhow::Result<T> + Send + 'static,
{
    if timeout.is_zero() {
        return Err(NativeWorkerError::TimedOut(format!(
            "{backend_label} capture timed out after 0 ms"
        )));
    }
    let permit = gate.try_acquire().map_err(|held| match held {
        NativeCaptureState::Stalled { since, .. } => NativeWorkerError::Stalled(format!(
            "a timed-out {backend_label} worker is still blocked after {} ms",
            since.elapsed().as_millis()
        )),
        _ => NativeWorkerError::Busy(format!("{backend_label} capture already in flight")),
    })?;
    let ticket = permit.ticket;
    let (sender, receiver) = mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name(thread_name.into())
        .spawn(move || {
            let result = autoreleasepool(|_| work());
            drop(permit);
            let _ = sender.send(result);
        })
        .map_err(|error| {
            NativeWorkerError::Failed(anyhow::anyhow!(
                "failed to start {backend_label} worker: {error}"
            ))
        })?;

    match receiver.recv_timeout(timeout) {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) => Err(NativeWorkerError::Failed(error)),
        Err(mpsc::RecvTimeoutError::Timeout) => {
            gate.mark_stalled(ticket);
            Err(NativeWorkerError::TimedOut(format!(
                "{backend_label} capture timed out after {} ms",
                timeout.as_millis()
            )))
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => Err(NativeWorkerError::Failed(
            anyhow::anyhow!("{backend_label} worker ended without a result"),
        )),
    }
}

#[cfg(test)]
fn run_native_capture_worker<T, F>(
    gate: &'static NativeCaptureGate,
    timeout: Duration,
    work: F,
) -> anyhow::Result<T>
where
    T: Send + 'static,
    F: FnOnce() -> anyhow::Result<T> + Send + 'static,
{
    run_bounded_worker(
        gate,
        "cua-sck-window-capture",
        "ScreenCaptureKit",
        timeout,
        work,
    )
    .map_err(NativeWorkerError::into_anyhow)
}

type WindowPlanCacheKey = (u32, WindowCaptureMode);
type WindowPlanCache = TimedCache<WindowPlanCacheKey, std::sync::Arc<WindowCapturePlan>>;

fn window_plan_cache() -> &'static Mutex<WindowPlanCache> {
    static CACHE: OnceLock<Mutex<WindowPlanCache>> = OnceLock::new();
    CACHE.get_or_init(|| {
        Mutex::new(TimedCache::new(
            WINDOW_PLAN_CACHE_TTL,
            WINDOW_PLAN_CACHE_CAPACITY,
        ))
    })
}

fn lock_window_plan_cache() -> std::sync::MutexGuard<'static, WindowPlanCache> {
    window_plan_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn clear_timed_cache<K, V, R>(cache: &Mutex<TimedCache<K, V>>, release: R)
where
    K: Eq + Hash + Clone,
    R: FnOnce(Vec<V>),
{
    let evicted = {
        let mut guard = cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.clear()
    };
    if !evicted.is_empty() {
        release(evicted);
    }
}

fn invalidate_window_plan_cache() {
    clear_timed_cache(window_plan_cache(), |evicted| {
        autoreleasepool(|_| drop(evicted));
    });
}

fn invalidate_capture_caches() {
    invalidate_main_display_cache();
    invalidate_window_plan_cache();
}

fn check_capture_consent_with<F, I>(blocked_reason: F, invalidate: I) -> anyhow::Result<()>
where
    F: FnOnce() -> Option<String>,
    I: FnOnce(),
{
    match blocked_reason() {
        Some(reason) => {
            invalidate();
            Err(anyhow::anyhow!(reason))
        }
        None => Ok(()),
    }
}

fn wake_for_capture_with<W, E, I>(wake: W, invalidate: I) -> anyhow::Result<()>
where
    W: FnOnce() -> Result<(), E>,
    E: Into<anyhow::Error>,
    I: FnOnce(),
{
    if let Err(error) = wake() {
        invalidate();
        return Err(error.into());
    }
    Ok(())
}

fn finish_bounded_worker_with<T, I>(
    result: Result<T, NativeWorkerError>,
    invalidate: I,
) -> Result<T, NativeWorkerError>
where
    I: FnOnce(),
{
    if matches!(result, Err(NativeWorkerError::TimedOut(_))) {
        invalidate();
    }
    result
}

/// Look up shareable content and build a filter + pixel config for
/// `expected_identity.mode`. Runs outside the cache lock.
fn build_window_capture_plan(
    window_id: u32,
    expected_identity: WindowCaptureIdentity,
) -> anyhow::Result<std::sync::Arc<WindowCapturePlan>> {
    build_window_capture_plan_inner(
        window_id,
        expected_identity,
        expected_identity.mode.allows_display_crop(),
    )
}

fn build_window_capture_plan_inner(
    window_id: u32,
    expected_identity: WindowCaptureIdentity,
    allow_display_crop: bool,
) -> anyhow::Result<std::sync::Arc<WindowCapturePlan>> {
    use screencapturekit::prelude::{SCContentFilter, SCShareableContent};

    let content = SCShareableContent::get()
        .map_err(|e| anyhow::anyhow!("SCShareableContent::get failed: {e}"))?;

    let window = content
        .windows()
        .into_iter()
        .find(|w| w.window_id() == window_id)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "ScreenCaptureKit: window id {window_id} not found in shareable content \
                 (closed, not capturable, or no longer listed)"
            )
        })?;

    let frame = window.frame();
    let is_on_screen = window.is_on_screen();
    let owner_pid = window
        .owning_application()
        .map(|application| application.process_id())
        .ok_or_else(|| {
            anyhow::anyhow!("ScreenCaptureKit: window id {window_id} has no owning application")
        })?;
    let displays = content.displays();
    let candidates: Vec<DisplayCandidate> = displays
        .iter()
        .map(|display| display_candidate_from_id_and_frame(display.display_id(), display.frame()))
        .collect();
    let main_display_id = current_main_display_id();
    let display_binding = window_display_binding(
        expected_identity.mode,
        is_on_screen,
        frame,
        &candidates,
        main_display_id,
    );
    let actual_identity = WindowCaptureIdentity::new(
        expected_identity.mode,
        owner_pid,
        window.window_layer(),
        is_on_screen,
        frame,
        display_binding,
    );
    if actual_identity != expected_identity {
        anyhow::bail!(
            "ScreenCaptureKit: window id {window_id} changed identity while capture was prepared"
        );
    }

    // A desktop-independent window filter (`init(desktopIndependentWindow:)`)
    // composites the parent window and shrinks it into the child's bounds when
    // targeting an attached macOS sheet or Chromium/Electron modal child
    // window (trycua/cua#9254), leaving pixel coordinates off target and
    // padding the rest of the frame with transparency/black. For one-shot
    // snapshots when the window is on screen and fits within a single display,
    // capture only that window through a display filter cropped to its
    // display-local frame; use the desktop-independent filter for live
    // streams, off-screen/straddling windows, or when falling back from a
    // transparent display-cropped frame.
    let display_crop = if allow_display_crop {
        select_display_crop(
            expected_identity.mode,
            is_on_screen,
            frame,
            &candidates,
            main_display_id,
        )
    } else {
        None
    };

    let (filter, source_rect) = match display_crop {
        Some((display_idx, rect)) => {
            let mut filter = SCContentFilter::create()
                .with_display(&displays[display_idx])
                .with_including_windows(&[&window])
                .build();
            // Defense-in-depth: never include the system menu bar in a
            // single-window display-cropped capture.
            filter.set_include_menu_bar(false);
            (filter, Some(rect))
        }
        None => (SCContentFilter::create().with_window(&window).build(), None),
    };

    // Pixel output size = content_rect * point_pixel_scale (macOS 14+ filter info).
    // For a display-cropped window filter, `filter.content_rect()` spans the
    // whole display rather than the cropped window, so use the window's frame.
    // https://docs.rs/screencapturekit/6.0.1/screencapturekit/
    let scale = f64::from(filter.point_pixel_scale());
    let (width_pts, height_pts) = {
        let rect = filter.content_rect();
        if source_rect.is_none() && content_rect_usable(rect) {
            (rect.size.width, rect.size.height)
        } else {
            (frame.size.width, frame.size.height)
        }
    };

    let out_w = rounded_pixel_dim(width_pts * scale, "width")?;
    let out_h = rounded_pixel_dim(height_pts * scale, "height")?;

    let config = window_capture_config_for_rect(out_w, out_h, source_rect);

    Ok(std::sync::Arc::new(WindowCapturePlan {
        verified_snapshot: AtomicBool::new(false),
        filter,
        config,
        identity: expected_identity,
        uses_display_crop: source_rect.is_some(),
    }))
}

fn finite_rect_edges(rect: screencapturekit::cg::CGRect) -> Option<(f64, f64, f64, f64)> {
    if !content_rect_usable(rect) || !rect.origin.x.is_finite() || !rect.origin.y.is_finite() {
        return None;
    }
    let right = rect.origin.x + rect.size.width;
    let bottom = rect.origin.y + rect.size.height;
    if !right.is_finite()
        || !bottom.is_finite()
        || right <= rect.origin.x
        || bottom <= rect.origin.y
    {
        return None;
    }
    Some((rect.origin.x, rect.origin.y, right, bottom))
}

fn rects_intersect(a: screencapturekit::cg::CGRect, b: screencapturekit::cg::CGRect) -> bool {
    let (Some((ax, ay, ar, ab)), Some((bx, by, br, bb))) =
        (finite_rect_edges(a), finite_rect_edges(b))
    else {
        return false;
    };
    ax < br && ar > bx && ay < bb && ab > by
}

/// Deterministically pick the single display containing `frame` for display-
/// cropped snapshot capture. Prefers `main_display_id`, then non-mirrored
/// displays, then the highest backing scale, then the lowest `display_id`.
fn select_display_crop(
    mode: WindowCaptureMode,
    is_on_screen: bool,
    frame: screencapturekit::cg::CGRect,
    candidates: &[DisplayCandidate],
    main_display_id: u32,
) -> Option<(usize, screencapturekit::cg::CGRect)> {
    if !mode.allows_display_crop() || !is_on_screen {
        return None;
    }
    candidates
        .iter()
        .enumerate()
        .filter_map(|(idx, candidate)| {
            source_rect_on_display(frame, candidate.frame).map(|rect| (idx, candidate, rect))
        })
        .min_by_key(|(_, candidate, _)| {
            let not_main = main_display_id == 0 || candidate.display_id != main_display_id;
            (
                not_main,
                candidate.is_mirrored,
                std::cmp::Reverse(candidate.scale_bits),
                candidate.display_id,
            )
        })
        .map(|(idx, _, rect)| (idx, rect))
}

fn fallback_scale_bits(
    frame: screencapturekit::cg::CGRect,
    candidates: &[DisplayCandidate],
    main_display_id: u32,
) -> u32 {
    let max_scale = |include_mirrored: bool| {
        candidates
            .iter()
            .filter(|c| (include_mirrored || !c.is_mirrored) && rects_intersect(frame, c.frame))
            .map(|c| c.scale_bits)
            .max()
    };
    max_scale(false)
        .or_else(|| max_scale(true))
        .or_else(|| {
            (main_display_id != 0)
                .then(|| {
                    candidates
                        .iter()
                        .find(|c| c.display_id == main_display_id)
                        .map(|c| c.scale_bits)
                })
                .flatten()
        })
        .unwrap_or(0)
}

fn window_display_binding(
    mode: WindowCaptureMode,
    is_on_screen: bool,
    frame: screencapturekit::cg::CGRect,
    candidates: &[DisplayCandidate],
    main_display_id: u32,
) -> WindowDisplayBinding {
    if let Some((idx, _)) =
        select_display_crop(mode, is_on_screen, frame, candidates, main_display_id)
    {
        let display = candidates[idx];
        return WindowDisplayBinding {
            display_id: Some(display.display_id),
            display_frame: Some(RectBits::from_cg_rect(display.frame)),
            point_pixel_scale: display.scale_bits,
        };
    }
    WindowDisplayBinding {
        display_id: None,
        display_frame: None,
        point_pixel_scale: fallback_scale_bits(frame, candidates, main_display_id),
    }
}

/// `frame` in `display`'s own coordinates, or `None` unless the display
/// holds all of it with finite, non-saturating coordinates.
fn source_rect_on_display(
    frame: screencapturekit::cg::CGRect,
    display: screencapturekit::cg::CGRect,
) -> Option<screencapturekit::cg::CGRect> {
    let (fx, fy, fr, fb) = finite_rect_edges(frame)?;
    let (dx, dy, dr, db) = finite_rect_edges(display)?;
    if fx < dx || fy < dy || fr > dr || fb > db {
        return None;
    }
    if (fx > dx && frame.size.width >= display.size.width)
        || (fy > dy && frame.size.height >= display.size.height)
    {
        return None;
    }
    let local_x = fx - dx;
    let local_y = fy - dy;
    let local = screencapturekit::cg::CGRect::new(
        if local_x == 0.0 { 0.0 } else { local_x },
        if local_y == 0.0 { 0.0 } else { local_y },
        frame.size.width,
        frame.size.height,
    );
    let (_, _, lr, lb) = finite_rect_edges(local)?;
    if local.origin.x < 0.0
        || local.origin.y < 0.0
        || lr > display.size.width
        || lb > display.size.height
    {
        return None;
    }
    Some(local)
}

/// Output configuration for a single-window capture.
///
/// The hardware pointer stays out. ScreenCaptureKit draws it by default, and
/// with a desktop-independent window filter it grows the captured area to
/// take in a pointer that sits outside the window, then shrinks that larger
/// area into the configured `width`x`height`. The window then shows up scaled
/// (for example to 96.5%) and offset inside an image whose size still matches
/// its bounds, so the frame check passes with scale 1 and every pixel
/// coordinate read off it lands off target. `screencapture -l` and the
/// SkyLight path never include the pointer either.
fn window_capture_config(
    out_w: u32,
    out_h: u32,
) -> screencapturekit::prelude::SCStreamConfiguration {
    screencapturekit::prelude::SCStreamConfiguration::new()
        .with_width(out_w)
        .with_height(out_h)
        .with_shows_cursor(false)
}

fn window_capture_config_for_rect(
    out_w: u32,
    out_h: u32,
    source_rect: Option<screencapturekit::cg::CGRect>,
) -> screencapturekit::prelude::SCStreamConfiguration {
    let config = window_capture_config(out_w, out_h);
    match source_rect {
        Some(rect) => config.with_source_rect(rect),
        None => config,
    }
}

/// Single-frame capture from an existing plan, kept as raw RGBA pixels.
///
/// https://developer.apple.com/documentation/screencapturekit/scscreenshotmanager
fn capture_window_from_plan(
    window_id: u32,
    plan: &WindowCapturePlan,
) -> anyhow::Result<CapturedImage> {
    use screencapturekit::screenshot_manager::SCScreenshotManager;

    let image = SCScreenshotManager::capture_image(&plan.filter, &plan.config).map_err(|e| {
        anyhow::anyhow!("SCScreenshotManager::capture_image failed for window {window_id}: {e}")
    })?;

    cgimage_to_rgba(&image, &format!("window {window_id}")).map(CapturedImage::Rgba)
}

/// Read a ScreenCaptureKit `CGImage`'s RGBA pixels after checking its geometry.
fn cgimage_to_rgba(
    image: &screencapturekit::screenshot_manager::CGImage,
    label: &str,
) -> anyhow::Result<RgbaFrame> {
    let width = checked_image_dim(image.width(), "CGImage width")?;
    let height = checked_image_dim(image.height(), "CGImage height")?;
    let rgba = cgimage_premultiplied_rgba(image.as_ptr(), width, height, label)?;
    Ok(RgbaFrame {
        width,
        height,
        rgba,
    })
}

#[repr(C)]
struct VImageBuffer {
    data: *mut std::ffi::c_void,
    height: std::ffi::c_ulong,
    width: std::ffi::c_ulong,
    row_bytes: usize,
}

#[repr(C)]
struct VImageCgImageFormat {
    bits_per_component: u32,
    bits_per_pixel: u32,
    color_space: *const std::ffi::c_void,
    bitmap_info: u32,
    version: u32,
    decode: *const f64,
    rendering_intent: i32,
}

const KV_IMAGE_NO_ALLOCATE: u32 = 512;

#[link(name = "Accelerate", kind = "framework")]
extern "C" {
    fn vImageBuffer_InitWithCGImage(
        buffer: *mut VImageBuffer,
        format: *mut VImageCgImageFormat,
        background_color: *const f64,
        image: *const std::ffi::c_void,
        flags: u32,
    ) -> isize;
}

/// Convert a `CGImageRef` of any pixel layout to tightly packed premultiplied
/// RGBA8 in device RGB, through vImage.
///
/// Drawing the image into a bitmap context yields the same bytes, but
/// CoreGraphics then keeps its own copy of the pixels in a cache it expects
/// to be purgeable. On Apple silicon the allocator can place that copy in a
/// block the process freed earlier, which cannot be made purgeable, so every
/// large capture stays resident until the system runs short of memory.
fn cgimage_premultiplied_rgba(
    image: *const std::ffi::c_void,
    width: u32,
    height: u32,
    label: &str,
) -> anyhow::Result<Vec<u8>> {
    use core_graphics::base::kCGImageAlphaPremultipliedLast;
    use core_graphics::color_space::CGColorSpace;
    use foreign_types::ForeignType;

    let row_bytes = width as usize * 4;
    let mut rgba = vec![0u8; row_bytes * height as usize];
    let color_space = CGColorSpace::create_device_rgb();
    let mut format = VImageCgImageFormat {
        bits_per_component: 8,
        bits_per_pixel: 32,
        color_space: color_space.as_ptr().cast::<std::ffi::c_void>(),
        bitmap_info: kCGImageAlphaPremultipliedLast,
        version: 0,
        decode: std::ptr::null(),
        rendering_intent: 0,
    };
    let mut buffer = VImageBuffer {
        data: rgba.as_mut_ptr().cast::<std::ffi::c_void>(),
        height: std::ffi::c_ulong::from(height),
        width: std::ffi::c_ulong::from(width),
        row_bytes,
    };
    // SAFETY: `image` is a live CGImageRef of `width`x`height`, `buffer`
    // describes `rgba` exactly, and `KV_IMAGE_NO_ALLOCATE` makes vImage write
    // into it. `color_space` outlives the call.
    let status = unsafe {
        vImageBuffer_InitWithCGImage(
            &mut buffer,
            &mut format,
            std::ptr::null(),
            image,
            KV_IMAGE_NO_ALLOCATE,
        )
    };
    if status != 0 {
        anyhow::bail!("vImageBuffer_InitWithCGImage failed for {label} with status {status}");
    }
    Ok(rgba)
}

enum CaptureIdentityValidation {
    Matched(CapturedImage),
    Changed(WindowCaptureIdentity),
}

impl CaptureIdentityValidation {
    fn has_verified_pixels(&self) -> bool {
        matches!(self, Self::Matched(image) if !image.is_empty() && !is_fully_transparent_image(image))
    }
}

/// Do not release bytes until WindowServer confirms that the window still has
/// the identity the plan was built for. The injected form keeps the TOCTOU
/// contract deterministic and independently testable.
fn capture_then_validate_identity<C, I>(
    expected_identity: WindowCaptureIdentity,
    capture: C,
    current_identity: I,
) -> anyhow::Result<CaptureIdentityValidation>
where
    C: FnOnce() -> anyhow::Result<CapturedImage>,
    I: FnOnce() -> anyhow::Result<WindowCaptureIdentity>,
{
    let bytes = capture()?;
    let actual_identity = current_identity()?;
    if actual_identity == expected_identity {
        Ok(CaptureIdentityValidation::Matched(bytes))
    } else {
        Ok(CaptureIdentityValidation::Changed(actual_identity))
    }
}

fn rgba_is_fully_transparent(rgba: &[u8]) -> bool {
    rgba.chunks_exact(4).all(|pixel| pixel[3] == 0)
}

fn is_fully_transparent_image(image: &CapturedImage) -> bool {
    match image {
        CapturedImage::Rgba(frame) => rgba_is_fully_transparent(&frame.rgba),
        CapturedImage::Png(_) => false,
    }
}

/// If a display-cropped snapshot returned a fully transparent frame while the
/// window identity still matched, run `fallback` (which rebuilds on
/// `desktopIndependentWindow:`). The injected form keeps the fallback contract
/// deterministic and testable without ScreenCaptureKit.
fn capture_with_transparent_fallback<F>(
    uses_display_crop: bool,
    outcome: CaptureIdentityValidation,
    fallback: F,
) -> anyhow::Result<CaptureIdentityValidation>
where
    F: FnOnce() -> anyhow::Result<CaptureIdentityValidation>,
{
    match outcome {
        CaptureIdentityValidation::Matched(ref image)
            if uses_display_crop && is_fully_transparent_image(image) =>
        {
            fallback()
        }
        other => Ok(other),
    }
}

fn capture_window_from_plan_validated(
    window_id: u32,
    plan: &WindowCapturePlan,
) -> anyhow::Result<CaptureIdentityValidation> {
    let result = capture_then_validate_identity(
        plan.identity,
        || capture_window_from_plan(window_id, plan),
        || current_window_capture_identity(window_id, plan.identity.mode),
    )?;
    plan.verified_snapshot
        .store(result.has_verified_pixels(), Ordering::Relaxed);
    Ok(result)
}

fn capture_snapshot_from_plan_validated(
    window_id: u32,
    plan: &std::sync::Arc<WindowCapturePlan>,
    deadline: Instant,
) -> anyhow::Result<CaptureIdentityValidation> {
    let outcome = capture_window_from_plan_validated(window_id, plan)?;
    capture_with_transparent_fallback(plan.uses_display_crop, outcome, || {
        if remaining_budget(deadline).is_none() {
            anyhow::bail!(
                "display-cropped capture of window {window_id} was fully transparent; \
                 capture deadline expired before desktop-independent fallback"
            );
        }
        tracing::debug!(
            window_id,
            "display-cropped window capture returned a fully transparent frame; \
             falling back to desktopIndependentWindow filter"
        );
        evict_window_capture_plan(window_id, WindowCaptureMode::Snapshot, plan);
        let fallback_plan = build_window_capture_plan_inner(window_id, plan.identity, false)
            .map_err(|error| {
                anyhow::anyhow!(
                    "display-cropped capture of window {window_id} was fully transparent; \
                     desktop-independent fallback plan failed: {error:#}"
                )
            })?;
        if remaining_budget(deadline).is_none() {
            anyhow::bail!(
                "display-cropped capture of window {window_id} was fully transparent; \
                 capture deadline expired before desktop-independent capture"
            );
        }
        let fallback_outcome = capture_window_from_plan_validated(window_id, &fallback_plan)
            .map_err(|error| {
                anyhow::anyhow!(
                    "display-cropped capture of window {window_id} was fully transparent; \
                     desktop-independent fallback capture failed: {error:#}"
                )
            })?;
        if let CaptureIdentityValidation::Matched(ref image) = fallback_outcome {
            if !is_fully_transparent_image(image) {
                let mut cache = lock_window_plan_cache();
                cache.insert_at(
                    (window_id, WindowCaptureMode::Snapshot),
                    std::sync::Arc::clone(&fallback_plan),
                    Instant::now(),
                );
            }
        }
        Ok(fallback_outcome)
    })
}

fn evict_window_capture_plan(
    window_id: u32,
    mode: WindowCaptureMode,
    plan: &std::sync::Arc<WindowCapturePlan>,
) {
    let mut cache = lock_window_plan_cache();
    cache.remove_if(&(window_id, mode), |stored| {
        std::sync::Arc::ptr_eq(stored, plan)
    });
}

/// A successful capture discovered that the window mutated. Rebuild once for
/// the observed identity; a second mutation fails closed so stale bytes can
/// never escape and the shell compatibility path can take over.
fn retry_after_identity_change(
    window_id: u32,
    stale_plan: &std::sync::Arc<WindowCapturePlan>,
    actual_identity: WindowCaptureIdentity,
    deadline: Instant,
) -> anyhow::Result<CapturedImage> {
    if remaining_budget(deadline).is_none() {
        evict_window_capture_plan(window_id, stale_plan.identity.mode, stale_plan);
        anyhow::bail!(
            "ScreenCaptureKit: window id {window_id} changed identity and capture deadline expired before retry"
        );
    }
    let mode = actual_identity.mode;
    evict_window_capture_plan(window_id, stale_plan.identity.mode, stale_plan);
    let rebuilt = build_window_capture_plan(window_id, actual_identity)?;
    {
        let mut cache = lock_window_plan_cache();
        cache.insert_at(
            (window_id, mode),
            std::sync::Arc::clone(&rebuilt),
            Instant::now(),
        );
    }

    match capture_snapshot_from_plan_validated(window_id, &rebuilt, deadline) {
        Ok(CaptureIdentityValidation::Matched(bytes)) => Ok(bytes),
        Ok(CaptureIdentityValidation::Changed(_)) => {
            evict_window_capture_plan(window_id, mode, &rebuilt);
            anyhow::bail!(
                "ScreenCaptureKit: window id {window_id} changed identity again during retry"
            )
        }
        Err(error) => {
            evict_window_capture_plan(window_id, mode, &rebuilt);
            Err(error)
        }
    }
}

/// Native ScreenCaptureKit single-frame window capture (in-process PNG).
///
/// Uses `SCScreenshotManager` (display-cropped when on screen inside one
/// display, `desktopIndependentWindow:` otherwise or when a display-cropped
/// frame comes back fully transparent) — see module docs for Apple + crate
/// source URLs. No subprocess/temp/base64. Warm hits reuse a bounded
/// 15-second filter/config plan cache.
fn screenshot_window_bytes_sck_inner(
    window_id: u32,
    deadline: Instant,
) -> anyhow::Result<CapturedImage> {
    let mode = WindowCaptureMode::Snapshot;
    let identity = current_window_capture_identity(window_id, mode)?;
    let cached = {
        let mut cache = lock_window_plan_cache();
        cache.get_cloned_at(&(window_id, mode), Instant::now())
    };

    if let Some(plan) = cached {
        if plan.identity != identity {
            evict_window_capture_plan(window_id, mode, &plan);
        } else {
            match capture_snapshot_from_plan_validated(window_id, &plan, deadline) {
                Ok(CaptureIdentityValidation::Matched(bytes)) => return Ok(bytes),
                Ok(CaptureIdentityValidation::Changed(actual_identity)) => {
                    return retry_after_identity_change(
                        window_id,
                        &plan,
                        actual_identity,
                        deadline,
                    );
                }
                Err(first_err) => {
                    // Drop only this Arc if it is still the cached value.
                    evict_window_capture_plan(window_id, mode, &plan);
                    if remaining_budget(deadline).is_none() {
                        return Err(anyhow::anyhow!(
                            "ScreenCaptureKit window {window_id}: cached plan capture failed: \
                             {first_err:#}; capture deadline expired before rebuild"
                        ));
                    }

                    let rebuilt = match build_window_capture_plan(window_id, identity) {
                        Ok(plan) => plan,
                        Err(build_err) => {
                            return Err(anyhow::anyhow!(
                                "ScreenCaptureKit window {window_id}: cached plan capture failed: \
                             {first_err:#}; rebuild failed: {build_err:#}"
                            ));
                        }
                    };

                    {
                        let mut cache = lock_window_plan_cache();
                        cache.insert_at(
                            (window_id, mode),
                            std::sync::Arc::clone(&rebuilt),
                            Instant::now(),
                        );
                    }

                    match capture_snapshot_from_plan_validated(window_id, &rebuilt, deadline) {
                        Ok(CaptureIdentityValidation::Matched(bytes)) => return Ok(bytes),
                        Ok(CaptureIdentityValidation::Changed(_)) => {
                            evict_window_capture_plan(window_id, mode, &rebuilt);
                            return Err(anyhow::anyhow!(
                                "ScreenCaptureKit window {window_id}: cached plan capture failed: \
                             {first_err:#}; window changed identity during retry"
                            ));
                        }
                        Err(retry_err) => {
                            evict_window_capture_plan(window_id, mode, &rebuilt);
                            return Err(anyhow::anyhow!(
                                "ScreenCaptureKit window {window_id}: cached plan capture failed: \
                             {first_err:#}; retry after rebuild failed: {retry_err:#}"
                            ));
                        }
                    }
                }
            }
        }
    }

    if remaining_budget(deadline).is_none() {
        anyhow::bail!("ScreenCaptureKit window {window_id}: capture deadline expired");
    }

    // Cache miss: build outside the lock, then insert, then capture.
    // Failed builds are never inserted. Capture failure returns as-is (no
    // pointless second rebuild) so the shell fallback can run.
    let plan = build_window_capture_plan(window_id, identity)?;
    {
        let mut cache = lock_window_plan_cache();
        cache.insert_at(
            (window_id, mode),
            std::sync::Arc::clone(&plan),
            Instant::now(),
        );
    }
    match capture_snapshot_from_plan_validated(window_id, &plan, deadline) {
        Ok(CaptureIdentityValidation::Matched(bytes)) => Ok(bytes),
        Ok(CaptureIdentityValidation::Changed(actual_identity)) => {
            retry_after_identity_change(window_id, &plan, actual_identity, deadline)
        }
        Err(error) => {
            evict_window_capture_plan(window_id, mode, &plan);
            Err(error)
        }
    }
}

/// Bound the dependency's synchronous callback wrappers without permitting an
/// unbounded number of detached workers. Ownership of the gate permit and all
/// ScreenCaptureKit/CF objects stays on the worker until it really returns.
fn screenshot_window_bytes_sck_within(
    window_id: u32,
    deadline: Instant,
) -> Result<CapturedImage, BackendAttemptError> {
    let started = Instant::now();
    let timeout = remaining_budget(deadline).unwrap_or(Duration::ZERO);
    let image = finish_bounded_worker_with(
        run_bounded_worker(
            native_capture_gate(),
            "cua-sck-window-capture",
            "ScreenCaptureKit",
            timeout,
            move || screenshot_window_bytes_sck_inner(window_id, deadline),
        ),
        invalidate_capture_caches,
    )
    .map_err(|error| {
        let outcome = error.outcome();
        let detail = error.into_anyhow();
        BackendAttemptError {
            outcome,
            error: anyhow::anyhow!(
                "ScreenCaptureKit capture failed for window {window_id}: {detail:#}; \
                 using shell fallback"
            ),
        }
    })?;
    capture_warmup().mark_ready_if_not_already(elapsed_ms(started));
    Ok(image)
}

/// Work out the native pixel size and scale (exactly 1.0 or 2.0) a capture of
/// `window` would have, without taking one.
///
/// `None` means "take the capture": the window is one whose capture size does
/// not follow from its bounds with certainty, or a capture would be refused
/// for a missing consent or Screen Recording grant. The capture then answers,
/// with its own error where it has one. Checks run cheapest first.
pub(crate) fn computed_window_size(
    window: &crate::windows::WindowDescription,
) -> Option<((u32, u32), f64)> {
    let size = computed_window_size_in(
        window,
        &active_display_candidates(),
        current_main_display_id(),
        |display_id| known_display_scale(&core_graphics::display::CGDisplay::new(display_id)),
    )?;
    // Attached sheets and child windows, and Open/Save panels, are the
    // surfaces a capture has shown as something other than their bounds
    // (#2237, #9254).
    let certain = window_size_is_certain(
        || crate::input::skylight::query_window_parent(window.window_id),
        || crate::windows::on_current_space_for_description(window),
        || crate::windows::is_open_save_panel(window),
        || refuse_without_direct_capture_consent().is_ok(),
        crate::permissions::status::screen_recording_granted,
    );
    certain.then_some(size)
}

fn window_size_is_certain(
    query_parent: impl FnOnce() -> Option<Option<u32>>,
    on_current_space: impl FnOnce() -> Option<bool>,
    is_open_save_panel: impl FnOnce() -> bool,
    has_direct_capture_consent: impl FnOnce() -> bool,
    screen_recording_granted: impl FnOnce() -> bool,
) -> bool {
    query_parent() == Some(None)
        && on_current_space() != Some(false)
        && !is_open_save_panel()
        && has_direct_capture_consent()
        && screen_recording_granted()
}

/// The size the display-cropped snapshot plan would request for `window`
/// ([`build_window_capture_plan_inner`]): same display choice, same rounding.
///
/// `None` unless that plan certainly applies: a visible normal-level window,
/// wholly inside the only display it touches, whose mode reports exactly 1x or
/// 2x. Alerts and panels (other layers) are left to the capture.
fn computed_window_size_in(
    window: &crate::windows::WindowDescription,
    displays: &[DisplayCandidate],
    main_display_id: u32,
    known_scale: impl Fn(u32) -> Option<f32>,
) -> Option<((u32, u32), f64)> {
    if window.layer != 0 || window.alpha <= 0.0 {
        return None;
    }
    let bounds = &window.bounds;
    let frame = screencapturekit::cg::CGRect::new(bounds.x, bounds.y, bounds.width, bounds.height);
    let (index, _) = select_display_crop(
        WindowCaptureMode::Snapshot,
        window.is_on_screen,
        frame,
        displays,
        main_display_id,
    )?;
    if displays
        .iter()
        .filter(|display| rects_intersect(frame, display.frame))
        .count()
        != 1
    {
        return None;
    }
    let scale = f64::from(known_scale(displays[index].display_id)?);
    if scale != 1.0 && scale != 2.0 {
        return None;
    }
    let width = rounded_pixel_dim(bounds.width * scale, "width").ok()?;
    let height = rounded_pixel_dim(bounds.height * scale, "height").ok()?;
    Some(((width, height), scale))
}

/// Capture a window by its `window_id` (CGWindowID).
/// Returns raw PNG bytes or an error.
///
/// Tries ScreenCaptureKit first; falls back to the `screencapture` CLI and
/// SkyLight within [`DEFAULT_WINDOW_CAPTURE_TIMEOUT`].
pub fn screenshot_window_bytes(window_id: u32) -> anyhow::Result<Vec<u8>> {
    screenshot_window_image(window_id)?.into_png()
}

/// Capture a window by its `window_id` (CGWindowID), keeping the raw pixels
/// when the backend has them so the caller resizes and encodes only once
/// ([`CapturedImage::encode`]). Bounded by [`DEFAULT_WINDOW_CAPTURE_TIMEOUT`].
pub fn screenshot_window_image(window_id: u32) -> anyhow::Result<CapturedImage> {
    // Resolve Space routing before starting the capture deadline so slow
    // WindowServer Space IPC does not steal budget before capture starts.
    let off_space = crate::windows::window_on_current_space_by_id(window_id) == Some(false);
    screenshot_window_image_within(
        window_id,
        Instant::now() + DEFAULT_WINDOW_CAPTURE_TIMEOUT,
        off_space,
    )
    .result
}

/// Share of remaining capture budget given to the primary backend
/// (ScreenCaptureKit on the current Space; SkyLight off-Space) when at least
/// one fallback backend still follows it (70%, reserving 1.5 s of the default
/// 5 s deadline for fallbacks).
const PRIMARY_BACKEND_BUDGET_NUM: u32 = 7;
const PRIMARY_BACKEND_BUDGET_DEN: u32 = 10;

/// Target budget kept in reserve for the final in-process SkyLight fallback
/// when invoking the `screencapture` subprocess ahead of it (capped at
/// two-thirds of the remaining budget so smaller deadlines split cleanly).
const SKYLIGHT_FALLBACK_RESERVE: Duration = Duration::from_millis(1_000);
const SKYLIGHT_FALLBACK_RESERVE_NUM: u32 = 2;
const SKYLIGHT_FALLBACK_RESERVE_DEN: u32 = 3;

/// Compute the per-backend sub-deadline so a stalled primary or subprocess
/// backend cannot consume 100% of the remaining budget and starve subsequent
/// fallbacks. The final enabled backend receives the entire remaining budget.
fn backend_deadline(
    backend: CaptureBackend,
    now: Instant,
    remaining: Duration,
    remaining_fallbacks: &[CaptureBackend],
    shell_disabled: bool,
) -> Instant {
    let has_fallback = remaining_fallbacks
        .iter()
        .any(|next| *next != CaptureBackend::Screencapture || !shell_disabled);
    if !has_fallback {
        return now + remaining;
    }
    let share = match backend {
        CaptureBackend::Screencapturekit | CaptureBackend::Skylight => {
            remaining.saturating_mul(PRIMARY_BACKEND_BUDGET_NUM) / PRIMARY_BACKEND_BUDGET_DEN
        }
        CaptureBackend::Screencapture => {
            let max_reserve = remaining.saturating_mul(SKYLIGHT_FALLBACK_RESERVE_NUM)
                / SKYLIGHT_FALLBACK_RESERVE_DEN;
            remaining.saturating_sub(SKYLIGHT_FALLBACK_RESERVE.min(max_reserve))
        }
        CaptureBackend::Consent => remaining,
    };
    now + share.max(Duration::from_millis(1)).min(remaining)
}

/// Capture a window within a single monotonic `deadline` covering direct-
/// capture consent, ScreenCaptureKit, `screencapture`, and SkyLight.
///
/// Callers pass `off_space` from their preflight window lookup so Space-
/// membership WindowServer IPC runs outside `deadline` instead of consuming
/// budget before ScreenCaptureKit starts.
pub(crate) fn screenshot_window_image_within(
    window_id: u32,
    deadline: Instant,
    off_space: bool,
) -> WindowCaptureOutcome {
    let started = Instant::now();
    let consent_timeout = remaining_budget(deadline).unwrap_or(Duration::ZERO);
    if let Some(reason) = crate::capture_consent::capture_blocked_reason_within(consent_timeout) {
        invalidate_capture_caches();
        let timed_out = reason.starts_with(crate::capture_consent::CONSENT_UNREADABLE_CODE);
        let ms = elapsed_ms(started);
        return WindowCaptureOutcome {
            result: Err(anyhow::anyhow!("{reason}")),
            backend: None,
            timed_out,
            elapsed_ms: ms,
            attempts: vec![CaptureAttempt {
                backend: CaptureBackend::Consent,
                ms,
                outcome: if timed_out {
                    CaptureAttemptOutcome::Timeout
                } else {
                    CaptureAttemptOutcome::Error
                },
                retake: false,
                detail: Some(reason),
            }],
        };
    }
    let mut outcome = capture_window_with_budget_for_shell(
        window_id,
        off_space,
        screencapture_disabled(),
        deadline,
        screenshot_window_bytes_sck_within,
        screenshot_window_bytes_shell_within,
        screenshot_window_bytes_skylight_within,
    );
    outcome.elapsed_ms = elapsed_ms(started);
    outcome
}

/// Route a window capture by Space under one monotonic `deadline`.
///
/// Off the current Space, SkyLight goes first and the public chain follows. On
/// the current Space, ScreenCaptureKit and `screencapture` go first and
/// SkyLight is the last resort. When another enabled fallback remains, each
/// backend gets a capped share of the remaining budget via [`backend_deadline`]
/// so a slow backend cannot starve later fallbacks; once `deadline` expires,
/// remaining backends are skipped without starting. When every backend fails,
/// the error preserves every context.
#[cfg(test)]
fn capture_window_with_budget<N, F, S>(
    window_id: u32,
    off_space: bool,
    deadline: Instant,
    sck: N,
    shell: F,
    skylight: S,
) -> WindowCaptureOutcome
where
    N: FnMut(u32, Instant) -> Result<CapturedImage, BackendAttemptError>,
    F: FnMut(u32, Instant) -> Result<CapturedImage, BackendAttemptError>,
    S: FnMut(u32, Instant) -> Result<CapturedImage, BackendAttemptError>,
{
    capture_window_with_budget_for_shell(
        window_id, off_space, false, deadline, sck, shell, skylight,
    )
}

fn capture_window_with_budget_for_shell<N, F, S>(
    window_id: u32,
    off_space: bool,
    shell_disabled: bool,
    deadline: Instant,
    sck: N,
    shell: F,
    skylight: S,
) -> WindowCaptureOutcome
where
    N: FnMut(u32, Instant) -> Result<CapturedImage, BackendAttemptError>,
    F: FnMut(u32, Instant) -> Result<CapturedImage, BackendAttemptError>,
    S: FnMut(u32, Instant) -> Result<CapturedImage, BackendAttemptError>,
{
    capture_window_with_clock(
        window_id,
        off_space,
        shell_disabled,
        deadline,
        Instant::now,
        sck,
        shell,
        skylight,
    )
}

#[allow(clippy::too_many_arguments)]
fn capture_window_with_clock<C, N, F, S>(
    window_id: u32,
    off_space: bool,
    shell_disabled: bool,
    deadline: Instant,
    mut clock: C,
    mut sck: N,
    mut shell: F,
    mut skylight: S,
) -> WindowCaptureOutcome
where
    C: FnMut() -> Instant,
    N: FnMut(u32, Instant) -> Result<CapturedImage, BackendAttemptError>,
    F: FnMut(u32, Instant) -> Result<CapturedImage, BackendAttemptError>,
    S: FnMut(u32, Instant) -> Result<CapturedImage, BackendAttemptError>,
{
    let started = clock();
    let order = if off_space {
        [
            CaptureBackend::Skylight,
            CaptureBackend::Screencapturekit,
            CaptureBackend::Screencapture,
        ]
    } else {
        [
            CaptureBackend::Screencapturekit,
            CaptureBackend::Screencapture,
            CaptureBackend::Skylight,
        ]
    };

    let mut attempts = Vec::with_capacity(order.len());
    let mut errors = Vec::with_capacity(order.len());
    for (index, backend) in order.into_iter().enumerate() {
        let now = clock();
        let Some(remaining) = remaining_budget_at(deadline, now) else {
            attempts.push(CaptureAttempt {
                backend,
                ms: 0,
                outcome: CaptureAttemptOutcome::SkippedBudget,
                retake: false,
                detail: Some("capture deadline expired".into()),
            });
            continue;
        };
        let attempt_deadline =
            backend_deadline(backend, now, remaining, &order[index + 1..], shell_disabled);
        let attempt_started = now;
        let response = match backend {
            CaptureBackend::Screencapturekit => sck(window_id, attempt_deadline),
            CaptureBackend::Screencapture => shell(window_id, attempt_deadline),
            CaptureBackend::Skylight => skylight(window_id, attempt_deadline),
            CaptureBackend::Consent => unreachable!("consent runs before backend routing"),
        };
        let ms = elapsed_ms_at(attempt_started, clock());
        match response {
            Ok(image) if !image.is_empty() => {
                attempts.push(CaptureAttempt {
                    backend,
                    ms,
                    outcome: CaptureAttemptOutcome::Ok,
                    retake: false,
                    detail: None,
                });
                return WindowCaptureOutcome {
                    result: Ok(image),
                    backend: Some(backend),
                    timed_out: false,
                    elapsed_ms: elapsed_ms_at(started, clock()),
                    attempts,
                };
            }
            Ok(_) => {
                let message = format!("{} produced empty bytes", backend.label());
                attempts.push(CaptureAttempt {
                    backend,
                    ms,
                    outcome: CaptureAttemptOutcome::Empty,
                    retake: false,
                    detail: Some(message.clone()),
                });
                errors.push(message);
            }
            Err(err) => {
                let detail = format!("{:#}", err.error);
                attempts.push(CaptureAttempt {
                    backend,
                    ms,
                    outcome: err.outcome,
                    retake: false,
                    detail: Some(detail.clone()),
                });
                errors.push(format!("{}: {detail}", backend.label()));
            }
        }
    }

    let timed_out = attempts.iter().any(|attempt| {
        matches!(
            attempt.outcome,
            CaptureAttemptOutcome::Timeout | CaptureAttemptOutcome::SkippedBudget
        )
    });
    if timed_out {
        errors.push("capture deadline expired".into());
    }
    let joined = errors.join("; ");
    let message = if off_space {
        format!("window {window_id} is on another Space; {joined}")
    } else {
        format!("window {window_id} capture failed: {joined}")
    };
    WindowCaptureOutcome {
        result: Err(anyhow::anyhow!(message)),
        backend: None,
        timed_out,
        elapsed_ms: elapsed_ms_at(started, clock()),
        attempts,
    }
}

/// Off-Space capture through `SLSHWCaptureWindowList`, bounded on its own
/// single-slot worker so a blocked WindowServer call returns at `deadline` and
/// holds at most one thread.
fn screenshot_window_bytes_skylight_within(
    window_id: u32,
    deadline: Instant,
) -> Result<CapturedImage, BackendAttemptError> {
    let timeout = remaining_budget(deadline).unwrap_or(Duration::ZERO);
    finish_bounded_worker_with(
        run_bounded_worker(
            skylight_capture_gate(),
            "cua-skylight-window-capture",
            "SkyLight",
            timeout,
            move || screenshot_window_bytes_skylight(window_id),
        ),
        invalidate_capture_caches,
    )
    .map_err(|error| BackendAttemptError {
        outcome: error.outcome(),
        error: error.into_anyhow(),
    })
}

/// Off-Space capture through `SLSHWCaptureWindowList` (see module docs).
fn screenshot_window_bytes_skylight(window_id: u32) -> anyhow::Result<CapturedImage> {
    let image = crate::input::skylight::hw_capture_window(window_id).ok_or_else(|| {
        anyhow::anyhow!("SLSHWCaptureWindowList returned no image for window {window_id}")
    })?;
    core_cgimage_to_rgba(&image, &format!("window {window_id}")).map(CapturedImage::Rgba)
}

/// Read a CoreGraphics image of any pixel layout as straight-alpha RGBA8.
/// Fails on a fully transparent image, which is what WindowServer hands back
/// for a window with no backing store.
fn core_cgimage_to_rgba(
    image: &core_graphics::image::CGImage,
    label: &str,
) -> anyhow::Result<RgbaFrame> {
    use foreign_types::ForeignType;

    let width = checked_image_dim(image.width(), "CGImage width")?;
    let height = checked_image_dim(image.height(), "CGImage height")?;
    let mut rgba = cgimage_premultiplied_rgba(
        image.as_ptr().cast::<std::ffi::c_void>(),
        width,
        height,
        label,
    )?;
    if !unpremultiply_rgba(&mut rgba) {
        anyhow::bail!("capture of {label} is fully transparent (no window content)");
    }
    Ok(RgbaFrame {
        width,
        height,
        rgba,
    })
}

/// Convert premultiplied RGBA8 to straight alpha in place. Returns whether
/// any pixel is visible (alpha > 0).
fn unpremultiply_rgba(rgba: &mut [u8]) -> bool {
    let mut visible = false;
    for pixel in rgba.chunks_exact_mut(4) {
        let alpha = u16::from(pixel[3]);
        if alpha == 0 {
            continue;
        }
        visible = true;
        if alpha < 255 {
            for channel in &mut pixel[..3] {
                *channel = ((u16::from(*channel) * 255 + alpha / 2) / alpha).min(255) as u8;
            }
        }
    }
    visible
}

/// The system screenshot tool, by absolute path so an inherited `PATH` cannot
/// pick another program.
const SCREENCAPTURE: &str = "/usr/sbin/screencapture";

/// `1` keeps the driver from starting `screencapture`, `0` allows it. Unset, an
/// embedded driver keeps it off and a standalone one allows it.
pub const DISABLE_SCREENCAPTURE_ENV: &str = "CUA_DRIVER_DISABLE_SCREENCAPTURE";

/// An embedded host cannot always pass the variable (an SDK whose environment
/// allowlist predates it drops it), and the tool's privacy prompts and
/// temporary capture files land under the host's identity, so embedded
/// drivers keep it off unless the host explicitly allows it.
fn screencapture_disabled_by(value: Option<&std::ffi::OsStr>, embedded: bool) -> bool {
    match value.and_then(std::ffi::OsStr::to_str) {
        Some("1") => true,
        Some("0") => false,
        _ => embedded,
    }
}

fn screencapture_disabled() -> bool {
    screencapture_disabled_by(
        std::env::var_os(DISABLE_SCREENCAPTURE_ENV).as_deref(),
        host_owned_runtime(),
    )
}

/// Set once for the life of a runtime a host app owns without `--embedded`:
/// the SDK's private worker, whose cleared environment has no embedded marker.
static HOST_OWNED_RUNTIME: AtomicBool = AtomicBool::new(false);

/// Gives this process the embedded default for `screencapture` (off unless the
/// host sets `CUA_DRIVER_DISABLE_SCREENCAPTURE=0`), without the rest of
/// embedded mode.
pub fn treat_as_host_owned() {
    HOST_OWNED_RUNTIME.store(true, Ordering::Relaxed);
}

fn host_owned_runtime() -> bool {
    cua_driver_core::embedded_mode() || HOST_OWNED_RUNTIME.load(Ordering::Relaxed)
}

/// The command for `screencapture`, or an error when it is off.
fn screencapture_command(disabled: bool) -> anyhow::Result<Command> {
    if disabled {
        anyhow::bail!(
            "screencapture is off for this driver (embedded hosts by default, or \
             {DISABLE_SCREENCAPTURE_ENV}=1)"
        );
    }
    Ok(Command::new(SCREENCAPTURE))
}

/// Capture the full main display.
/// Returns raw PNG bytes or an error.
pub fn screenshot_display_bytes() -> anyhow::Result<Vec<u8>> {
    screenshot_display_image()?.into_png()
}

fn screenshot_display_image() -> anyhow::Result<CapturedImage> {
    refuse_without_direct_capture_consent()?;
    display_capture_with(
        screencapture_disabled(),
        || screenshot_display_bytes_tool().map(CapturedImage::Png),
        || run_main_display_sck_worker(None),
    )
}

/// Picks how to capture the whole display: `screencapture`, or ScreenCaptureKit
/// when the host turned the tool off.
fn display_capture_with<R, T, N>(disabled: bool, tool: T, native: N) -> anyhow::Result<R>
where
    T: FnOnce() -> anyhow::Result<R>,
    N: FnOnce() -> anyhow::Result<R>,
{
    if disabled {
        native()
    } else {
        tool()
    }
}

fn screenshot_display_bytes_tool() -> anyhow::Result<Vec<u8>> {
    let capture = SecureCapturePath::new("display.png")?;
    let tmp_path = capture.file.to_string_lossy().into_owned();

    let output = screencapture_command(false)?
        .args(["-x", &tmp_path])
        .output()?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        if stderr.is_empty() {
            anyhow::bail!(
                "screencapture failed for main display with status {}",
                output.status
            );
        }
        anyhow::bail!(
            "screencapture failed for main display with status {}: {stderr}",
            output.status
        );
    }

    let bytes = std::fs::read(&capture.file)?;

    if bytes.is_empty() {
        anyhow::bail!("screencapture produced empty output for main display");
    }
    Ok(bytes)
}

/// Name reported in `agent_overlay_capture.method` for the macOS mechanism.
pub const OVERLAY_EXCLUSION_METHOD: &str = "screencapturekit_excluding_windows";

/// Display captures run on their own single ScreenCaptureKit worker so a
/// window capture in flight never forces the agent's desktop capture onto the
/// fallback that cannot exclude the overlay.
const DISPLAY_CAPTURE_NATIVE_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a verified main-display `SCDisplay` handle (and optional excluded
/// overlay `SCWindow` handle) stays reusable while the live CoreGraphics
/// display ID, bounds, pixel dimensions, backing scale, and overlay window ID
/// remain unchanged.
const DISPLAY_HANDLE_CACHE_TTL: Duration = Duration::from_secs(15);

fn display_capture_gate() -> &'static NativeCaptureGate {
    static GATE: NativeCaptureGate = NativeCaptureGate::new();
    &GATE
}

/// Cheap CoreGraphics fingerprint for the cached main `SCDisplay` handle.
///
/// Any main-display switch, bounds change, pixel-dimension change, or backing
/// scale change alters this fingerprint and immediately misses and evicts the
/// cached handle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DisplayCaptureIdentity {
    display_id: u32,
    bounds: RectBits,
    pixels_wide: u64,
    pixels_high: u64,
    point_pixel_scale: u32,
}

impl DisplayCaptureIdentity {
    fn new(
        display_id: u32,
        bounds: RectBits,
        pixels_wide: u64,
        pixels_high: u64,
        point_pixel_scale: f32,
    ) -> Self {
        Self {
            display_id,
            bounds,
            pixels_wide,
            pixels_high,
            point_pixel_scale: scale_to_bits(point_pixel_scale),
        }
    }
}

struct CachedMainDisplayHandles<D, W> {
    display: std::sync::Arc<D>,
    overlay: Option<(u32, std::sync::Arc<W>)>,
}

impl<D, W> Clone for CachedMainDisplayHandles<D, W> {
    fn clone(&self) -> Self {
        Self {
            display: std::sync::Arc::clone(&self.display),
            overlay: self
                .overlay
                .as_ref()
                .map(|(window_id, window)| (*window_id, std::sync::Arc::clone(window))),
        }
    }
}

impl<D, W> CachedMainDisplayHandles<D, W> {
    fn overlay_id(&self) -> Option<u32> {
        self.overlay.as_ref().map(|(window_id, _)| *window_id)
    }

    fn overlay_handle(&self) -> Option<&W> {
        self.overlay.as_ref().map(|(_, window)| window.as_ref())
    }

    fn ptr_eq(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.display, &other.display)
            && match (&self.overlay, &other.overlay) {
                (Some((left_id, left_win)), Some((right_id, right_win))) => {
                    left_id == right_id && std::sync::Arc::ptr_eq(left_win, right_win)
                }
                (None, None) => true,
                _ => false,
            }
    }
}

struct CachedMainDisplay<D, W> {
    identity: DisplayCaptureIdentity,
    handles: CachedMainDisplayHandles<D, W>,
    inserted_at: Instant,
}

/// Single-slot TTL cache for the main display's retained `SCDisplay` handle
/// and optional excluded overlay `SCWindow` handle.
///
/// Mutating operations return any evicted handles so callers release them
/// outside the mutex (and inside an Objective-C autorelease pool for
/// ScreenCaptureKit objects).
struct MainDisplayCache<D, W> {
    ttl: Duration,
    entry: Option<CachedMainDisplay<D, W>>,
}

impl<D, W> MainDisplayCache<D, W> {
    const fn new(ttl: Duration) -> Self {
        Self { ttl, entry: None }
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.entry.is_none()
    }

    /// Return cloned handles if `identity` and `excluded_window_id` match and
    /// the entry age is strictly below `ttl`. On TTL expiry or any display or
    /// overlay mismatch, evicts the stored entry immediately and returns it as
    /// the second tuple element so the caller can release it outside the lock.
    #[allow(clippy::type_complexity)]
    fn get_at(
        &mut self,
        identity: &DisplayCaptureIdentity,
        excluded_window_id: Option<u32>,
        now: Instant,
    ) -> (
        Option<CachedMainDisplayHandles<D, W>>,
        Option<CachedMainDisplayHandles<D, W>>,
    ) {
        let is_fresh_match = match self.entry.as_ref() {
            Some(entry) => {
                let age = now
                    .checked_duration_since(entry.inserted_at)
                    .unwrap_or(Duration::ZERO);
                entry.identity == *identity
                    && entry.handles.overlay_id() == excluded_window_id
                    && age < self.ttl
            }
            None => return (None, None),
        };
        if is_fresh_match {
            let handles = self.entry.as_ref().map(|entry| entry.handles.clone());
            (handles, None)
        } else {
            let evicted = self.entry.take().map(|entry| entry.handles);
            (None, evicted)
        }
    }

    /// Store `handles` for `identity`, returning any replaced handles to
    /// release outside the lock.
    fn insert_at(
        &mut self,
        identity: DisplayCaptureIdentity,
        handles: CachedMainDisplayHandles<D, W>,
        now: Instant,
    ) -> Option<CachedMainDisplayHandles<D, W>> {
        self.entry
            .replace(CachedMainDisplay {
                identity,
                handles,
                inserted_at: now,
            })
            .map(|previous| previous.handles)
    }

    /// Remove the stored entry only when it holds the exact display and overlay
    /// `Arc` pointers in `handles`, avoiding clobbering a newer entry inserted
    /// concurrently.
    fn remove_if_ptr_eq(
        &mut self,
        handles: &CachedMainDisplayHandles<D, W>,
    ) -> Option<CachedMainDisplayHandles<D, W>> {
        let matches = self
            .entry
            .as_ref()
            .is_some_and(|entry| entry.handles.ptr_eq(handles));
        if matches {
            self.entry.take().map(|entry| entry.handles)
        } else {
            None
        }
    }

    /// Clear any cached handles, returning them to release outside the lock.
    fn clear(&mut self) -> Option<CachedMainDisplayHandles<D, W>> {
        self.entry.take().map(|entry| entry.handles)
    }
}

type CachedMainDisplaySckHandles = CachedMainDisplayHandles<
    screencapturekit::shareable_content::SCDisplay,
    screencapturekit::shareable_content::SCWindow,
>;
type MainDisplaySckCache = MainDisplayCache<
    screencapturekit::shareable_content::SCDisplay,
    screencapturekit::shareable_content::SCWindow,
>;

fn main_display_cache() -> &'static Mutex<MainDisplaySckCache> {
    // `SCDisplay` and `SCWindow` wrap Swift/ObjC-retained ScreenCaptureKit
    // objects and implement `Send + Sync`; `Arc` shares ownership across
    // captures without holding the mutex during FFI release.
    static CACHE: Mutex<MainDisplaySckCache> =
        Mutex::new(MainDisplayCache::new(DISPLAY_HANDLE_CACHE_TTL));
    &CACHE
}

fn lock_main_display_cache<D, W>(
    cache: &Mutex<MainDisplayCache<D, W>>,
) -> std::sync::MutexGuard<'_, MainDisplayCache<D, W>> {
    cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn release_display_handles(handles: CachedMainDisplaySckHandles) {
    // Release inside an autorelease pool so callers outside the capture worker
    // thread (such as consent refusal or timeout invalidation) never accumulate
    // autoreleased Objective-C temporaries.
    autoreleasepool(|_| drop(handles));
}

fn clear_main_display_cache<D, W, R>(cache: &Mutex<MainDisplayCache<D, W>>, release: R)
where
    R: FnOnce(CachedMainDisplayHandles<D, W>),
{
    let evicted = {
        let mut guard = lock_main_display_cache(cache);
        guard.clear()
    };
    if let Some(handles) = evicted {
        release(handles);
    }
}

fn invalidate_main_display_cache() {
    clear_main_display_cache(main_display_cache(), release_display_handles);
}

fn window_owned_by_pid(
    window: Option<crate::windows::WindowDescription>,
    expected_pid: Option<i32>,
) -> bool {
    expected_pid.is_some_and(|pid| window.is_some_and(|desc| desc.pid == pid))
}

fn overlay_window_owned_by_self(window_id: u32) -> bool {
    window_owned_by_pid(
        crate::windows::describe_window(window_id),
        i32::try_from(std::process::id()).ok(),
    )
}

fn current_main_display_identity() -> DisplayCaptureIdentity {
    use core_graphics::display::CGDisplay;

    let display_id = current_main_display_id();
    let display = CGDisplay::new(display_id);
    let bounds = display.bounds();
    DisplayCaptureIdentity::new(
        display_id,
        RectBits {
            x: f64_bits(bounds.origin.x),
            y: f64_bits(bounds.origin.y),
            width: f64_bits(bounds.size.width),
            height: f64_bits(bounds.size.height),
        },
        display.pixels_wide(),
        display.pixels_high(),
        display_point_pixel_scale(&display),
    )
}

/// Run a main-display capture through `cache` within `deadline`.
///
/// A fresh entry matching `current_identity()` and `excluded_window_id` skips
/// `fetch_display`. When `excluded_window_id` is `Some(wid)`, a cached entry is
/// reused only after `overlay_owned_by_self(wid)` confirms outside the cache
/// mutex that `wid` still belongs to this process; otherwise the cached entry
/// is evicted and re-enumerated. If `capture` fails with cached handles, those
/// handles are evicted immediately and the capture retries at most once with a
/// fresh fetch while `deadline` still has remaining budget. Fresh handles are
/// cached only after `capture` succeeds while the live display identity,
/// overlay ownership, and deadline still hold.
#[allow(clippy::too_many_arguments)]
fn capture_with_display_cache<D, W, R, Now, Id, Owned, Fetch, Capture, Release>(
    cache: &Mutex<MainDisplayCache<D, W>>,
    excluded_window_id: Option<u32>,
    deadline: Instant,
    mut now: Now,
    mut current_identity: Id,
    mut overlay_owned_by_self: Owned,
    mut fetch_display: Fetch,
    mut capture: Capture,
    mut release: Release,
) -> anyhow::Result<R>
where
    Now: FnMut() -> Instant,
    Id: FnMut() -> DisplayCaptureIdentity,
    Owned: FnMut(u32) -> bool,
    Fetch: FnMut(
        DisplayCaptureIdentity,
        Option<u32>,
    ) -> anyhow::Result<CachedMainDisplayHandles<D, W>>,
    Capture: FnMut(&D, Option<&W>) -> anyhow::Result<R>,
    Release: FnMut(CachedMainDisplayHandles<D, W>),
{
    let identity = current_identity();
    let (cached, evicted) = {
        let mut guard = lock_main_display_cache(cache);
        guard.get_at(&identity, excluded_window_id, now())
    };
    if let Some(handles) = evicted {
        release(handles);
    }

    let mut invalidated_cached_overlay = false;
    let cached = match cached {
        Some(cached_handles)
            if excluded_window_id.is_some_and(|wid| !overlay_owned_by_self(wid)) =>
        {
            invalidated_cached_overlay = true;
            let removed = {
                let mut guard = lock_main_display_cache(cache);
                guard.remove_if_ptr_eq(&cached_handles)
            };
            if let Some(handles) = removed {
                release(handles);
            }
            release(cached_handles);
            None
        }
        other => other,
    };

    let first_err = if let Some(cached_handles) = cached {
        match capture(&cached_handles.display, cached_handles.overlay_handle()) {
            Ok(result) => {
                release(cached_handles);
                return Ok(result);
            }
            Err(err) => {
                let removed = {
                    let mut guard = lock_main_display_cache(cache);
                    guard.remove_if_ptr_eq(&cached_handles)
                };
                if let Some(handles) = removed {
                    release(handles);
                }
                release(cached_handles);
                Some(err)
            }
        }
    } else {
        None
    };

    if remaining_budget_at(deadline, now()).is_none() {
        return match first_err {
            Some(err) => Err(anyhow::anyhow!(
                "ScreenCaptureKit main display: cached handle capture failed: {err:#}; \
                 capture deadline expired before retry"
            )),
            None => Err(anyhow::anyhow!(
                "ScreenCaptureKit main display: capture deadline expired"
            )),
        };
    }

    // Re-read the live identity before retrying so a display reconfiguration
    // that caused the cached-handle failure fetches the new display.
    let fetch_identity = if first_err.is_some() || invalidated_cached_overlay {
        current_identity()
    } else {
        identity
    };
    let fetched_at = now();
    let fresh = match fetch_display(fetch_identity, excluded_window_id) {
        Ok(handles) => handles,
        Err(fetch_err) => {
            let cleared = {
                let mut guard = lock_main_display_cache(cache);
                guard.clear()
            };
            if let Some(handles) = cleared {
                release(handles);
            }
            return match first_err {
                Some(err) => Err(anyhow::anyhow!(
                    "ScreenCaptureKit main display: cached handle capture failed: {err:#}; \
                     refresh failed: {fetch_err:#}"
                )),
                None => Err(fetch_err),
            };
        }
    };

    if remaining_budget_at(deadline, now()).is_none() {
        release(fresh);
        return match first_err {
            Some(err) => Err(anyhow::anyhow!(
                "ScreenCaptureKit main display: cached handle capture failed: {err:#}; \
                 capture deadline expired after refresh"
            )),
            None => Err(anyhow::anyhow!(
                "ScreenCaptureKit main display: capture deadline expired after refresh"
            )),
        };
    }

    match capture(&fresh.display, fresh.overlay_handle()) {
        Ok(result) => {
            if current_identity() == fetch_identity
                && excluded_window_id.is_none_or(&mut overlay_owned_by_self)
                && remaining_budget_at(deadline, now()).is_some()
            {
                let replaced = {
                    let mut guard = lock_main_display_cache(cache);
                    guard.insert_at(fetch_identity, fresh.clone(), fetched_at)
                };
                if let Some(handles) = replaced {
                    release(handles);
                }
            }
            release(fresh);
            Ok(result)
        }
        Err(capture_err) => {
            release(fresh);
            match first_err {
                Some(err) => Err(anyhow::anyhow!(
                    "ScreenCaptureKit main display: cached handle capture failed: {err:#}; \
                     retry with fresh handle failed: {capture_err:#}"
                )),
                None => Err(capture_err),
            }
        }
    }
}

fn run_main_display_sck_worker(excluded_window_id: Option<u32>) -> anyhow::Result<CapturedImage> {
    let deadline = Instant::now() + DISPLAY_CAPTURE_NATIVE_TIMEOUT;
    let result = finish_bounded_worker_with(
        run_bounded_worker(
            display_capture_gate(),
            "cua-sck-window-capture",
            "ScreenCaptureKit",
            DISPLAY_CAPTURE_NATIVE_TIMEOUT,
            move || screenshot_main_display_sck(excluded_window_id, deadline),
        ),
        invalidate_capture_caches,
    );
    result.map_err(NativeWorkerError::into_anyhow)
}

/// macOS adapter of `cursor_overlay::capture_exclusion`: nothing is hidden on
/// screen; the capture itself leaves the overlay window out through a
/// ScreenCaptureKit display filter, so the cursor never flickers for the user
/// and external recorders keep seeing it.
struct OverlayExcluder;

impl cursor_overlay::capture_exclusion::OverlayCaptureExcluder for OverlayExcluder {
    type Hidden = u32;

    fn exclude(&self) -> cursor_overlay::capture_exclusion::ExclusionStart<u32> {
        use cursor_overlay::capture_exclusion::ExclusionStart;
        match crate::cursor::overlay::overlay_window_id() {
            Some(window_id) if crate::cursor::overlay::overlay_may_show_pixels() => {
                ExclusionStart::Excluded {
                    method: OVERLAY_EXCLUSION_METHOD,
                    hidden: window_id,
                }
            }
            // No overlay window, or nothing painted in it: the plain display
            // capture has no overlay pixels to leave out.
            _ => ExclusionStart::NotPresent,
        }
    }

    fn restore(&self, _window_id: u32) {}
}

/// Capture the main display for the agent as PNG bytes with the Driver's
/// cursor overlay window left out, and report how that went.
///
/// `screencapture` cannot leave a window out and costs a process and a file,
/// so it is only the fallback when ScreenCaptureKit fails.
pub fn screenshot_display_bytes_excluding_overlay() -> anyhow::Result<(
    Vec<u8>,
    cursor_overlay::capture_exclusion::AgentOverlayCapture,
)> {
    let (image, overlay) = screenshot_display_image_excluding_overlay()?;
    Ok((image.into_png()?, overlay))
}

/// Capture the main display for the agent with the Driver's cursor overlay
/// window left out, keeping raw RGBA pixels when ScreenCaptureKit succeeds so
/// callers can resize and encode once via [`CapturedImage::encode`].
///
/// `screencapture` cannot leave a window out and costs a process and a file,
/// so it is only the fallback when ScreenCaptureKit fails.
pub fn screenshot_display_image_excluding_overlay() -> anyhow::Result<(
    CapturedImage,
    cursor_overlay::capture_exclusion::AgentOverlayCapture,
)> {
    use cursor_overlay::capture_exclusion::{capture_excluding_overlays, ResidualCheck};
    refuse_without_direct_capture_consent()?;
    wake_for_capture_with(
        crate::display_awake::wake_for_capture,
        invalidate_capture_caches,
    )?;
    capture_excluding_overlays(&OverlayExcluder, |overlay| {
        let Some(&overlay_window_id) = overlay else {
            return match run_main_display_sck_worker(None) {
                Ok(image) => Ok((image, ResidualCheck::Clean)),
                // With `screencapture` off the fallback is this same capture.
                Err(error) if screencapture_disabled() => Err(error),
                Err(error) => {
                    tracing::warn!("ScreenCaptureKit display capture failed: {error:#}");
                    Ok((screenshot_display_image()?, ResidualCheck::Clean))
                }
            };
        };
        match run_main_display_sck_worker(Some(overlay_window_id)) {
            Ok(image) => Ok((image, ResidualCheck::Clean)),
            Err(error) => {
                tracing::warn!(
                    "ScreenCaptureKit display capture without the overlay failed: {error:#}"
                );
                let image = screenshot_display_image()?;
                Ok((
                    image,
                    ResidualCheck::Residual {
                        reason: format!(
                            "ScreenCaptureKit could not capture the display without the \
                             overlay window ({error:#}); the full-display fallback includes \
                             every on-screen window"
                        ),
                    },
                ))
            }
        }
    })
}

fn main_display_from_content(
    content: &screencapturekit::prelude::SCShareableContent,
    main_display_id: u32,
) -> anyhow::Result<screencapturekit::shareable_content::SCDisplay> {
    content
        .displays()
        .into_iter()
        .find(|display| display.display_id() == main_display_id)
        .ok_or_else(|| {
            anyhow::anyhow!("ScreenCaptureKit does not list the main display {main_display_id}")
        })
}

fn fetch_main_display_sck(
    identity: DisplayCaptureIdentity,
    excluded_window_id: Option<u32>,
) -> anyhow::Result<CachedMainDisplaySckHandles> {
    use screencapturekit::prelude::SCShareableContent;

    let content = SCShareableContent::get()
        .map_err(|e| anyhow::anyhow!("SCShareableContent::get failed: {e}"))?;
    let display = main_display_from_content(&content, identity.display_id)?;
    let overlay = excluded_window_id
        .map(|window_id| {
            let window = content
                .windows()
                .into_iter()
                .find(|window| window.window_id() == window_id)
                .ok_or_else(|| {
                    anyhow::anyhow!("ScreenCaptureKit does not list the overlay window {window_id}")
                })?;
            if !overlay_window_owned_by_self(window_id) {
                anyhow::bail!("overlay window {window_id} is not owned by this process");
            }
            Ok::<_, anyhow::Error>((window_id, std::sync::Arc::new(window)))
        })
        .transpose()?;
    Ok(CachedMainDisplayHandles {
        display: std::sync::Arc::new(display),
        overlay,
    })
}

fn capture_main_display_with_handle(
    display: &screencapturekit::shareable_content::SCDisplay,
    overlay: Option<&screencapturekit::shareable_content::SCWindow>,
) -> anyhow::Result<CapturedImage> {
    use screencapturekit::prelude::{SCContentFilter, SCStreamConfiguration};
    use screencapturekit::screenshot_manager::SCScreenshotManager;

    let excluded: Vec<&screencapturekit::shareable_content::SCWindow> =
        overlay.into_iter().collect();
    let mut filter = SCContentFilter::create()
        .with_display(display)
        .with_excluding_windows(&excluded)
        .build();
    // `screencapture` includes the menu bar; keep the same image.
    filter.set_include_menu_bar(true);

    let scale = f64::from(filter.point_pixel_scale());
    let rect = filter.content_rect();
    let (width_pts, height_pts) = if content_rect_usable(rect) {
        (rect.size.width, rect.size.height)
    } else {
        let frame = display.frame();
        (frame.size.width, frame.size.height)
    };
    let config = SCStreamConfiguration::new()
        .with_width(rounded_pixel_dim(width_pts * scale, "width")?)
        .with_height(rounded_pixel_dim(height_pts * scale, "height")?)
        // `screencapture -x` leaves the hardware pointer out too.
        .with_shows_cursor(false);

    let image = SCScreenshotManager::capture_image(&filter, &config)
        .map_err(|e| anyhow::anyhow!("SCScreenshotManager::capture_image failed: {e}"))?;
    cgimage_to_rgba(&image, "main display").map(CapturedImage::Rgba)
}

/// Main display at native pixel size through a ScreenCaptureKit display
/// filter, with `excluded_window_id` (the overlay) left out. Requires macOS 14
/// for `SCScreenshotManager`.
///
/// `SCScreenshotManager.captureImage(in:)` would skip the shareable-content
/// query, but macOS keeps the `CGImage` and `IOSurface` of every call alive
/// for the life of the process. Repeated captures reuse the short-TTL cached
/// `SCDisplay` and optional excluded overlay `SCWindow` handles keyed by live
/// CoreGraphics display geometry and `excluded_window_id` (verifying overlay
/// owner PID before reuse) to avoid redundant `SCShareableContent::get` IPC
/// round-trips.
fn screenshot_main_display_sck(
    excluded_window_id: Option<u32>,
    deadline: Instant,
) -> anyhow::Result<CapturedImage> {
    capture_with_display_cache(
        main_display_cache(),
        excluded_window_id,
        deadline,
        Instant::now,
        current_main_display_identity,
        overlay_window_owned_by_self,
        fetch_main_display_sck,
        capture_main_display_with_handle,
        release_display_handles,
    )
}

/// Skip an implicit capture that would make macOS show its one-time
/// direct-capture consent over the user's window (CUA-1792).
fn refuse_without_direct_capture_consent() -> anyhow::Result<()> {
    check_capture_consent_with(
        crate::capture_consent::capture_blocked_reason,
        invalidate_capture_caches,
    )
}

/// Take one tiny frame of the main display through ScreenCaptureKit.
///
/// Listing shareable content does not make macOS ask for its direct-capture
/// consent; the first real capture does. The explicit grant flow calls this so
/// the consent appears there, while the user expects system prompts, and not
/// later over their window. Returns whether the frame came back.
pub fn capture_probe_frame() -> bool {
    let ok = capture_probe_frame_inner();
    if !ok {
        invalidate_capture_caches();
    }
    ok
}

fn capture_probe_frame_inner() -> bool {
    use screencapturekit::prelude::{SCContentFilter, SCShareableContent, SCStreamConfiguration};
    use screencapturekit::screenshot_manager::SCScreenshotManager;

    if crate::display_awake::wake_for_capture().is_err() {
        return false;
    }
    let Ok(content) = SCShareableContent::get() else {
        return false;
    };
    let Some(display) = content.displays().into_iter().next() else {
        return false;
    };
    let filter = SCContentFilter::create()
        .with_display(&display)
        .with_excluding_windows(&[])
        .build();
    let config = SCStreamConfiguration::new()
        .with_width(16)
        .with_height(16)
        .with_shows_cursor(false);
    SCScreenshotManager::capture_image(&filter, &config).is_ok()
}

/// Wall-clock bound for the asynchronous startup ScreenCaptureKit warm-up
/// probe. Matches `check_permissions`'s explicit direct-capture probe bound.
const CAPTURE_WARMUP_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, PartialEq, Eq)]
enum WarmupState {
    NotStarted,
    Warming,
    Ready {
        warmup_ms: u64,
    },
    Failed {
        reason: String,
        warmup_ms: Option<u64>,
    },
    Skipped {
        reason: &'static str,
    },
}

struct CaptureWarmup {
    state: Mutex<WarmupState>,
}

impl CaptureWarmup {
    const fn new() -> Self {
        Self {
            state: Mutex::new(WarmupState::NotStarted),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, WarmupState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn readiness(&self) -> cua_driver_core::health_report::CaptureReadiness {
        use cua_driver_core::health_report::CaptureReadiness;
        match &*self.lock() {
            WarmupState::NotStarted => CaptureReadiness {
                ready: false,
                reason: Some("not_started".into()),
                warmup_ms: None,
            },
            WarmupState::Warming => CaptureReadiness {
                ready: false,
                reason: Some("warming".into()),
                warmup_ms: None,
            },
            WarmupState::Ready { warmup_ms } => CaptureReadiness {
                ready: true,
                reason: None,
                warmup_ms: Some(*warmup_ms),
            },
            WarmupState::Failed { reason, warmup_ms } => CaptureReadiness {
                ready: false,
                reason: Some(reason.clone()),
                warmup_ms: *warmup_ms,
            },
            WarmupState::Skipped { reason } => CaptureReadiness {
                ready: false,
                reason: Some((*reason).into()),
                warmup_ms: None,
            },
        }
    }

    fn begin(&self) -> bool {
        let mut state = self.lock();
        if matches!(*state, WarmupState::Warming | WarmupState::Ready { .. }) {
            return false;
        }
        *state = WarmupState::Warming;
        true
    }

    fn finish(&self, next: WarmupState) {
        let mut state = self.lock();
        if matches!(*state, WarmupState::Ready { .. }) {
            return;
        }
        *state = next;
    }

    fn mark_ready_if_not_already(&self, warmup_ms: u64) {
        self.finish(WarmupState::Ready { warmup_ms });
    }

    fn run_with<G, C, P>(&self, screen_recording: G, consent_recorded: C, probe: P)
    where
        G: FnOnce() -> bool,
        C: FnOnce() -> bool,
        P: FnOnce() -> Result<bool, &'static str>,
    {
        if !screen_recording() {
            self.finish(WarmupState::Skipped {
                reason: "screen_recording_not_granted",
            });
            return;
        }
        if !consent_recorded() {
            self.finish(WarmupState::Skipped {
                reason: "direct_capture_consent_not_recorded",
            });
            return;
        }
        let started = Instant::now();
        match probe() {
            Ok(true) => {
                let warmup_ms = elapsed_ms(started);
                tracing::info!(warmup_ms, "ScreenCaptureKit startup warm-up succeeded");
                self.finish(WarmupState::Ready { warmup_ms });
            }
            Ok(false) => {
                let warmup_ms = elapsed_ms(started);
                tracing::warn!(
                    warmup_ms,
                    "ScreenCaptureKit startup warm-up probe returned no frame"
                );
                self.finish(WarmupState::Failed {
                    reason: "probe_returned_no_frame".into(),
                    warmup_ms: Some(warmup_ms),
                });
            }
            Err(reason) => {
                let warmup_ms = elapsed_ms(started);
                tracing::warn!(warmup_ms, reason, "ScreenCaptureKit startup warm-up failed");
                self.finish(WarmupState::Failed {
                    reason: reason.into(),
                    warmup_ms: Some(warmup_ms),
                });
            }
        }
    }

    fn start_async<G, C, P>(
        &'static self,
        screen_recording: G,
        consent_recorded: C,
        probe: P,
    ) -> bool
    where
        G: FnOnce() -> bool + Send + 'static,
        C: FnOnce() -> bool + Send + 'static,
        P: FnOnce() -> Result<bool, &'static str> + Send + 'static,
    {
        if !self.begin() {
            return false;
        }
        let spawned = std::thread::Builder::new()
            .name("cua-sck-warmup".into())
            .spawn(move || {
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    self.run_with(screen_recording, consent_recorded, probe);
                }));
                if outcome.is_err() {
                    self.finish(WarmupState::Failed {
                        reason: "warmup_panicked".into(),
                        warmup_ms: None,
                    });
                }
            });
        match spawned {
            Ok(_) => true,
            Err(error) => {
                self.finish(WarmupState::Failed {
                    reason: format!("spawn_failed: {error}"),
                    warmup_ms: None,
                });
                false
            }
        }
    }
}

fn capture_warmup() -> &'static CaptureWarmup {
    static WARMUP: CaptureWarmup = CaptureWarmup::new();
    &WARMUP
}

/// Cached process-wide ScreenCaptureKit warm-up readiness.
///
/// Never initiates a capture probe; returns `ready: true` only after a real
/// ScreenCaptureKit capture has completed in this process.
pub fn capture_readiness() -> cua_driver_core::health_report::CaptureReadiness {
    capture_warmup().readiness()
}

/// Trigger an asynchronous, non-blocking ScreenCaptureKit warm-up probe on the
/// shared window-capture worker when Screen Recording is granted and direct
/// capture consent is already recorded (so no system prompt is shown).
///
/// Safe to call repeatedly; no-ops while already warming or once ready.
pub fn start_capture_warmup() {
    let _ = capture_warmup().start_async(
        crate::permissions::status::screen_recording_granted,
        crate::capture_consent::direct_capture_consented,
        || match finish_bounded_worker_with(
            run_bounded_worker(
                native_capture_gate(),
                "cua-sck-warmup-probe",
                "ScreenCaptureKit",
                CAPTURE_WARMUP_TIMEOUT,
                || Ok(capture_probe_frame()),
            ),
            invalidate_capture_caches,
        ) {
            Ok(ready) => Ok(ready),
            Err(NativeWorkerError::TimedOut(_)) => Err("probe_timed_out"),
            Err(NativeWorkerError::Stalled(_)) => Err("worker_stalled"),
            Err(NativeWorkerError::Busy(_)) => Err("worker_busy"),
            Err(NativeWorkerError::Failed(_)) => Err("probe_failed"),
        },
    );
}

// PNG/JPEG/resize/crosshair helpers — re-exports of the shared
// `cua_driver_core::image_utils` module. The previous file-local copies were
// near-identical to the Windows and Linux versions; the dedup-audit
// (2026-05) moved them all to one place. See
// `CUA_DRIVER_RS_DEDUP_AUDIT.md` for the audit trail.

/// Downscale `png_bytes` so neither dimension exceeds `max_dim`.
/// If `max_dim == 0` or the image already fits, returns the original
/// bytes unchanged.
pub fn resize_png_if_needed(png_bytes: &[u8], max_dim: u32) -> anyhow::Result<Vec<u8>> {
    cua_driver_core::image_utils::resize_png_if_needed(png_bytes, max_dim)
}

/// Draw a red crosshair at pixel (cx, cy) on a PNG image and write to
/// `path`. Used by `click`'s `debug_image_out` param to verify
/// coordinate spaces. The crosshair uses top-left-origin coords
/// matching the click tool's convention.
pub fn write_crosshair_png(png_bytes: &[u8], cx: f64, cy: f64, path: &str) -> anyhow::Result<()> {
    cua_driver_core::image_utils::write_crosshair_png(png_bytes, cx, cy, path)
}

/// Parse width and height from a PNG file's IHDR chunk.
pub fn png_dimensions(data: &[u8]) -> anyhow::Result<(u32, u32)> {
    cua_driver_core::image_utils::png_dimensions(data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::rc::Rc;
    use std::sync::Arc;

    /// #5938: a person's `PATH` must not decide which program runs as `screencapture`.
    #[test]
    fn screencapture_runs_only_from_its_absolute_path() {
        let command = screencapture_command(false).expect("enabled by default");
        assert_eq!(command.get_program(), "/usr/sbin/screencapture");
    }

    /// #5938: a host that turns `screencapture` off gets an error, never the tool.
    #[test]
    fn a_host_can_turn_screencapture_off() {
        let error = screencapture_command(true).expect_err("turned off");
        assert!(error.to_string().contains(DISABLE_SCREENCAPTURE_ENV));
        assert!(screencapture_disabled_by(
            Some(std::ffi::OsStr::new("1")),
            false
        ));
        for value in [None, Some(""), Some("0"), Some("true")] {
            assert!(
                !screencapture_disabled_by(value.map(std::ffi::OsStr::new), false),
                "{value:?} keeps screencapture on"
            );
        }
    }

    /// #5938: an embedded host cannot always pass the variable (an SDK whose
    /// environment allowlist predates it drops it), and the tool's privacy
    /// prompts and temporary files land under the host's identity. Embedded
    /// drivers therefore keep `screencapture` off unless the host sets `0`.
    #[test]
    fn an_embedded_driver_keeps_screencapture_off_unless_the_host_allows_it() {
        let os = |value: &'static str| Some(std::ffi::OsStr::new(value));
        assert!(screencapture_disabled_by(None, true), "embedded default");
        assert!(
            screencapture_disabled_by(os(""), true),
            "empty value keeps the default"
        );
        assert!(screencapture_disabled_by(os("1"), true));
        assert!(
            !screencapture_disabled_by(os("0"), true),
            "explicit opt back in"
        );
        assert!(
            !screencapture_disabled_by(None, false),
            "standalone default unchanged"
        );
    }

    /// #5938: with the tool off, whole-display captures (recording snapshots,
    /// picture-in-picture) still get an image, through ScreenCaptureKit.
    #[test]
    fn display_capture_without_the_tool_uses_screencapturekit() {
        let native = display_capture_with(
            true,
            || panic!("screencapture must not run when the host turned it off"),
            || Ok(vec![1]),
        );
        assert_eq!(native.expect("native capture"), vec![1]);
        let tool = display_capture_with(false, || Ok(vec![2]), || panic!("tool path expected"));
        assert_eq!(tool.expect("tool capture"), vec![2]);
    }

    fn described(x: f64, y: f64, width: f64, height: f64) -> crate::windows::WindowDescription {
        crate::windows::WindowDescription {
            window_id: 7,
            pid: 42,
            app_name: String::new(),
            title: String::new(),
            bounds: crate::windows::WindowBounds {
                x,
                y,
                width,
                height,
            },
            layer: 0,
            is_on_screen: true,
            alpha: 1.0,
        }
    }

    /// A 2x main display with a 1x display on its left.
    fn mixed_scale_displays() -> [DisplayCandidate; 2] {
        let display = |display_id, x, width, height, scale: f32| DisplayCandidate {
            display_id,
            frame: screencapturekit::cg::CGRect::new(x, 0.0, width, height),
            scale_bits: scale_to_bits(scale),
            is_mirrored: false,
        };
        [
            display(1, 0.0, 1512.0, 982.0, 2.0),
            display(2, -2560.0, 2560.0, 1440.0, 1.0),
        ]
    }

    fn compute(window: &crate::windows::WindowDescription) -> Option<(u32, u32, f64)> {
        computed_window_size_in(window, &mixed_scale_displays(), 1, |id| {
            Some(if id == 1 { 2.0 } else { 1.0 })
        })
        .map(|((width, height), scale)| (width, height, scale))
    }

    #[test]
    fn computed_frame_uses_the_scale_of_the_display_holding_the_window() {
        assert_eq!(
            compute(&described(20.0, 30.0, 900.0, 682.0)),
            Some((1800, 1364, 2.0))
        );
        assert_eq!(
            compute(&described(-2000.0, 30.0, 900.0, 682.0)),
            Some((900, 682, 1.0))
        );
    }

    /// Rounding after scaling, like the capture plan: 100.25 pt is 201 px at
    /// 2x (200.5 rounds up), not 200.
    #[test]
    fn computed_frame_rounds_fractional_bounds_like_the_capture_plan() {
        assert_eq!(
            compute(&described(10.5, 10.5, 100.25, 60.2)),
            Some((201, 120, 2.0))
        );
        assert_eq!(
            compute(&described(-100.5, 10.5, 90.5, 60.4)),
            Some((91, 60, 1.0))
        );
    }

    #[test]
    fn windows_whose_capture_size_is_uncertain_are_left_to_the_capture() {
        let base = described(20.0, 30.0, 300.0, 200.0);
        assert!(compute(&base).is_some());

        let straddling = described(-150.0, 30.0, 300.0, 200.0);
        let past_the_edge = described(1400.0, 30.0, 300.0, 200.0);
        let no_bounds = described(0.0, 0.0, 0.0, 0.0);
        let nan_bounds = described(20.0, 30.0, f64::NAN, 200.0);
        let inf_bounds = described(20.0, 30.0, 300.0, f64::INFINITY);
        let mut off_screen = base.clone();
        off_screen.is_on_screen = false;
        let mut modal_panel = base.clone();
        modal_panel.layer = 8;
        let mut below_normal = base.clone();
        below_normal.layer = -1;
        let mut transparent = base.clone();
        transparent.alpha = 0.0;
        let mut negative_alpha = base.clone();
        negative_alpha.alpha = -0.1;
        for window in [
            straddling,
            past_the_edge,
            no_bounds,
            nan_bounds,
            inf_bounds,
            off_screen,
            modal_panel,
            below_normal,
            transparent,
            negative_alpha,
        ] {
            assert_eq!(compute(&window), None, "{window:?}");
        }

        // Empty display list, no usable display mode, a scale other than 1x or
        // 2x, and a second display over the same area (mirrored/overlapping).
        assert_eq!(computed_window_size_in(&base, &[], 1, |_| Some(2.0)), None);
        let displays = mixed_scale_displays();
        for scale in [None, Some(1.5), Some(3.0)] {
            assert_eq!(
                computed_window_size_in(&base, &displays, 1, |_| scale),
                None
            );
        }
        let mut mirrored = displays;
        mirrored[1].frame = displays[0].frame;
        assert_eq!(
            computed_window_size_in(&base, &mirrored, 1, |_| Some(2.0)),
            None
        );
    }

    #[test]
    fn window_size_certainty_gates_fail_closed_and_short_circuit() {
        let base = described(20.0, 30.0, 300.0, 200.0);
        let resolved = |certain: bool| certain.then_some(compute(&base)).flatten();

        // Confirmed top-level window on the active Space (or unreadable Space),
        // not an Open/Save panel, with consent and Screen Recording granted.
        assert_eq!(
            resolved(window_size_is_certain(
                || Some(None),
                || Some(true),
                || false,
                || true,
                || true,
            )),
            Some((600, 400, 2.0))
        );
        assert_eq!(
            resolved(window_size_is_certain(
                || Some(None),
                || None,
                || false,
                || true,
                || true,
            )),
            Some((600, 400, 2.0))
        );

        // Attached sheet / child window or unavailable parent query fails closed
        // before running Space, panel, consent, or Screen Recording checks.
        for parent in [Some(Some(99)), None] {
            assert!(!window_size_is_certain(
                || parent,
                || panic!("Space check should short-circuit for parent {parent:?}"),
                || panic!("panel check should short-circuit"),
                || panic!("consent check should short-circuit"),
                || panic!("Screen Recording check should short-circuit"),
            ));
        }

        // Off-Space window fails closed before scanning panels or checking TCC.
        assert!(!window_size_is_certain(
            || Some(None),
            || Some(false),
            || panic!("panel check should short-circuit when off-Space"),
            || panic!("consent check should short-circuit when off-Space"),
            || panic!("Screen Recording check should short-circuit when off-Space"),
        ));

        // Open/Save panel fails closed before checking consent or TCC.
        assert!(!window_size_is_certain(
            || Some(None),
            || Some(true),
            || true,
            || panic!("consent check should short-circuit for Open/Save panel"),
            || panic!("Screen Recording check should short-circuit for Open/Save panel"),
        ));

        // Missing direct-capture consent or Screen Recording grant fails closed.
        assert!(!window_size_is_certain(
            || Some(None),
            || Some(true),
            || false,
            || false,
            || panic!("Screen Recording check should short-circuit without consent"),
        ));
        assert!(!window_size_is_certain(
            || Some(None),
            || Some(true),
            || false,
            || true,
            || false,
        ));
    }

    /// Reads the size of every window on screen both ways. It captures, sends
    /// no input, and prints ids and sizes only.
    #[test]
    #[ignore = "needs a desktop session and the Screen Recording grant"]
    fn computed_frames_match_real_captures() {
        let mut compared = 0;
        for window in crate::windows::visible_windows_without_spaces() {
            let id = window.window_id;
            let Some(described) = crate::windows::describe_window(id) else {
                continue;
            };
            let Some((computed, scale)) = computed_window_size(&described) else {
                eprintln!("window {id}: left to the capture");
                continue;
            };
            let captured = screenshot_window_image(id)
                .and_then(|image| image.dimensions())
                .expect("capture");
            // A window resized in between proves nothing either way.
            if crate::windows::window_bounds_by_id(id).as_ref() != Some(&described.bounds) {
                continue;
            }
            eprintln!("window {id}: {captured:?} at {scale}x");
            assert_eq!(computed, captured, "window {id}");
            compared += 1;
        }
        assert!(compared > 0, "no window could be compared");
    }

    fn png(bytes: Vec<u8>) -> CapturedImage {
        CapturedImage::Png(bytes)
    }

    /// Regression for trycua/cua#9254: display-local crop coordinates must
    /// translate secondary-display origins and reject straddling or degenerate
    /// frames so those fall back to the desktop-independent window filter.
    #[test]
    fn source_rect_on_display_translates_contained_frames_and_rejects_straddling() {
        use screencapturekit::cg::CGRect;
        let secondary = CGRect::new(-1920.0, 0.0, 1920.0, 1080.0);
        let dialog = CGRect::new(-1650.0, 179.0, 448.0, 144.0);
        let rect = source_rect_on_display(dialog, secondary).expect("dialog inside display");
        assert_eq!(
            (
                rect.origin.x,
                rect.origin.y,
                rect.size.width,
                rect.size.height
            ),
            (270.0, 179.0, 448.0, 144.0)
        );

        let straddling = CGRect::new(-100.0, 179.0, 448.0, 144.0);
        assert!(source_rect_on_display(straddling, secondary).is_none());

        let zero_sized = CGRect::new(10.0, 10.0, 0.0, 144.0);
        assert!(
            source_rect_on_display(zero_sized, CGRect::new(0.0, 0.0, 1728.0, 1117.0)).is_none()
        );
    }

    #[test]
    fn source_rect_on_display_rejects_non_finite_and_saturating_bounds() {
        use screencapturekit::cg::CGRect;
        let normal_display = CGRect::new(0.0, 0.0, 1920.0, 1080.0);
        let normal_frame = CGRect::new(10.0, 20.0, 100.0, 80.0);

        for bad_frame in [
            CGRect::new(f64::NAN, 0.0, 100.0, 100.0),
            CGRect::new(0.0, f64::NAN, 100.0, 100.0),
            CGRect::new(f64::INFINITY, 0.0, 100.0, 100.0),
            CGRect::new(0.0, f64::NEG_INFINITY, 100.0, 100.0),
            CGRect::new(f64::MAX, 0.0, 100.0, 100.0),
            CGRect::new(0.0, f64::MAX, 100.0, 100.0),
            CGRect::new(f64::MAX, 0.0, f64::MAX, 100.0),
            CGRect::new(0.0, 0.0, f64::INFINITY, 100.0),
        ] {
            assert!(
                source_rect_on_display(bad_frame, normal_display).is_none(),
                "expected rejection for frame {bad_frame:?}"
            );
        }

        for bad_display in [
            CGRect::new(f64::NAN, 0.0, 1920.0, 1080.0),
            CGRect::new(0.0, f64::NAN, 1920.0, 1080.0),
            CGRect::new(f64::NEG_INFINITY, 0.0, 1920.0, 1080.0),
            CGRect::new(0.0, f64::INFINITY, 1920.0, 1080.0),
            CGRect::new(f64::MAX, 0.0, 1920.0, 1080.0),
            CGRect::new(f64::MAX, 0.0, f64::MAX, 1080.0),
        ] {
            assert!(
                source_rect_on_display(normal_frame, bad_display).is_none(),
                "expected rejection for display {bad_display:?}"
            );
        }

        // `f64::MAX` saturation where `origin + width` would overflow to +inf
        // or swallow the width/offset in IEEE-754 rounding.
        let huge_display = CGRect::new(0.0, 0.0, f64::MAX, 1080.0);
        assert!(
            source_rect_on_display(CGRect::new(f64::MAX, 0.0, 10.0, 10.0), huge_display).is_none()
        );
        assert!(
            source_rect_on_display(CGRect::new(1.0, 0.0, f64::MAX, 10.0), huge_display).is_none()
        );
        assert!(source_rect_on_display(
            CGRect::new(f64::MAX, 0.0, 1e308, 10.0),
            CGRect::new(f64::MAX, 0.0, 1e308, 100.0),
        )
        .is_none());
        // Local `local_x + width` saturates at `f64::MAX` even though global edges fit.
        assert!(source_rect_on_display(
            CGRect::new(-10.0, 0.0, 10.0, 10.0),
            CGRect::new(-f64::MAX, 0.0, f64::MAX, 100.0),
        )
        .is_none());
    }

    #[test]
    fn live_stream_mode_never_selects_display_crop_and_isolates_cache_keys() {
        use screencapturekit::cg::CGRect;
        let display_frame = CGRect::new(0.0, 0.0, 1920.0, 1080.0);
        let window_frame = CGRect::new(100.0, 100.0, 640.0, 480.0);
        let candidates = [DisplayCandidate {
            display_id: 1,
            frame: display_frame,
            scale_bits: scale_to_bits(2.0),
            is_mirrored: false,
        }];

        assert!(select_display_crop(
            WindowCaptureMode::Snapshot,
            true,
            window_frame,
            &candidates,
            1,
        )
        .is_some());
        assert!(select_display_crop(
            WindowCaptureMode::Snapshot,
            false,
            window_frame,
            &candidates,
            1,
        )
        .is_none());
        assert!(select_display_crop(
            WindowCaptureMode::LiveStream,
            true,
            window_frame,
            &candidates,
            1,
        )
        .is_none());
        assert!(!WindowCaptureMode::LiveStream.allows_display_crop());
        assert!(WindowCaptureMode::Snapshot.allows_display_crop());

        let live_binding = window_display_binding(
            WindowCaptureMode::LiveStream,
            true,
            window_frame,
            &candidates,
            1,
        );
        assert_eq!(live_binding.display_id, None);
        assert_eq!(live_binding.display_frame, None);

        let now = Instant::now();
        let mut cache: TimedCache<WindowPlanCacheKey, &'static str> =
            TimedCache::new(Duration::from_secs(2), 4);
        cache.insert_at((42, WindowCaptureMode::Snapshot), "snapshot", now);
        cache.insert_at((42, WindowCaptureMode::LiveStream), "live", now);
        assert_eq!(
            cache.get_cloned_at(&(42, WindowCaptureMode::Snapshot), now),
            Some("snapshot")
        );
        assert_eq!(
            cache.get_cloned_at(&(42, WindowCaptureMode::LiveStream), now),
            Some("live")
        );
    }

    #[test]
    fn mirrored_and_overlapping_displays_prefer_main_then_non_mirrored_then_scale_then_id() {
        use screencapturekit::cg::CGRect;
        let shared_frame = CGRect::new(0.0, 0.0, 1440.0, 900.0);
        let window_frame = CGRect::new(200.0, 150.0, 400.0, 300.0);

        let main = DisplayCandidate {
            display_id: 10,
            frame: shared_frame,
            scale_bits: scale_to_bits(1.0),
            is_mirrored: false,
        };
        let secondary_hi = DisplayCandidate {
            display_id: 2,
            frame: shared_frame,
            scale_bits: scale_to_bits(2.0),
            is_mirrored: false,
        };
        let mirror_dest = DisplayCandidate {
            display_id: 1,
            frame: shared_frame,
            scale_bits: scale_to_bits(3.0),
            is_mirrored: true,
        };

        // Main display wins regardless of iterator order, even with lower scale or higher id.
        let (idx_a, _) = select_display_crop(
            WindowCaptureMode::Snapshot,
            true,
            window_frame,
            &[secondary_hi, mirror_dest, main],
            10,
        )
        .expect("main selected");
        assert_eq!(idx_a, 2);
        let (idx_b, _) = select_display_crop(
            WindowCaptureMode::Snapshot,
            true,
            window_frame,
            &[main, secondary_hi, mirror_dest],
            10,
        )
        .expect("main selected first");
        assert_eq!(idx_b, 0);

        // When main is elsewhere, non-mirrored beats mirrored destination.
        let (idx_c, _) = select_display_crop(
            WindowCaptureMode::Snapshot,
            true,
            window_frame,
            &[mirror_dest, main],
            999,
        )
        .expect("non-mirrored source selected");
        assert_eq!(idx_c, 1);

        // Among non-main, non-mirrored displays, higher scale wins regardless of order.
        let (idx_d, _) = select_display_crop(
            WindowCaptureMode::Snapshot,
            true,
            window_frame,
            &[main, secondary_hi],
            999,
        )
        .expect("higher scale selected");
        assert_eq!(idx_d, 1);

        // Tie on scale breaks by lowest display_id.
        let secondary_same_scale = DisplayCandidate {
            display_id: 5,
            frame: shared_frame,
            scale_bits: scale_to_bits(2.0),
            is_mirrored: false,
        };
        let (idx_e, _) = select_display_crop(
            WindowCaptureMode::Snapshot,
            true,
            window_frame,
            &[secondary_same_scale, secondary_hi],
            999,
        )
        .expect("lowest display_id selected");
        assert_eq!(idx_e, 1);
    }

    #[test]
    fn window_capture_identity_changes_on_mode_visibility_display_and_scale() {
        use screencapturekit::cg::CGRect;
        let frame = CGRect::new(10.0, 20.0, 800.0, 600.0);
        let disp_a = RectBits::from_cg_rect(CGRect::new(0.0, 0.0, 1920.0, 1080.0));
        let disp_b = RectBits::from_cg_rect(CGRect::new(-1920.0, 0.0, 1920.0, 1080.0));
        let base_binding = WindowDisplayBinding {
            display_id: Some(1),
            display_frame: Some(disp_a),
            point_pixel_scale: scale_to_bits(2.0),
        };
        let base = WindowCaptureIdentity::new(
            WindowCaptureMode::Snapshot,
            10,
            0,
            true,
            frame,
            base_binding,
        );

        let same_neg_zero = WindowCaptureIdentity::new(
            WindowCaptureMode::Snapshot,
            10,
            0,
            true,
            frame,
            WindowDisplayBinding {
                display_id: Some(1),
                display_frame: Some(RectBits::from_cg_rect(CGRect::new(
                    -0.0, 0.0, 1920.0, 1080.0,
                ))),
                point_pixel_scale: scale_to_bits(2.0),
            },
        );
        assert_eq!(base, same_neg_zero);

        assert_ne!(
            base,
            WindowCaptureIdentity::new(
                WindowCaptureMode::LiveStream,
                10,
                0,
                true,
                frame,
                base_binding,
            ),
            "mode change must invalidate"
        );
        assert_ne!(
            base,
            WindowCaptureIdentity::new(
                WindowCaptureMode::Snapshot,
                10,
                0,
                false,
                frame,
                base_binding,
            ),
            "is_on_screen change must invalidate"
        );
        assert_ne!(
            base,
            WindowCaptureIdentity::new(
                WindowCaptureMode::Snapshot,
                10,
                0,
                true,
                frame,
                WindowDisplayBinding {
                    display_id: Some(2),
                    ..base_binding
                },
            ),
            "display_id change must invalidate"
        );
        assert_ne!(
            base,
            WindowCaptureIdentity::new(
                WindowCaptureMode::Snapshot,
                10,
                0,
                true,
                frame,
                WindowDisplayBinding {
                    display_id: None,
                    ..base_binding
                },
            ),
            "display_id removal must invalidate"
        );
        assert_ne!(
            base,
            WindowCaptureIdentity::new(
                WindowCaptureMode::Snapshot,
                10,
                0,
                true,
                frame,
                WindowDisplayBinding {
                    display_frame: Some(disp_b),
                    ..base_binding
                },
            ),
            "display_frame rearrangement must invalidate"
        );
        assert_ne!(
            base,
            WindowCaptureIdentity::new(
                WindowCaptureMode::Snapshot,
                10,
                0,
                true,
                frame,
                WindowDisplayBinding {
                    display_frame: None,
                    ..base_binding
                },
            ),
            "display_frame removal must invalidate"
        );
        assert_ne!(
            base,
            WindowCaptureIdentity::new(
                WindowCaptureMode::Snapshot,
                10,
                0,
                true,
                frame,
                WindowDisplayBinding {
                    point_pixel_scale: scale_to_bits(1.0),
                    ..base_binding
                },
            ),
            "1x vs 2x scale change must invalidate"
        );
    }

    #[test]
    fn transparent_display_crop_triggers_desktop_independent_fallback() {
        use screencapturekit::cg::CGRect;
        let transparent = CapturedImage::Rgba(RgbaFrame {
            width: 2,
            height: 2,
            rgba: vec![0u8; 16],
        });
        let opaque = CapturedImage::Rgba(RgbaFrame {
            width: 1,
            height: 1,
            rgba: vec![10, 20, 30, 255],
        });
        assert!(is_fully_transparent_image(&transparent));
        assert!(!is_fully_transparent_image(&opaque));
        assert!(!CaptureIdentityValidation::Matched(transparent.clone()).has_verified_pixels());
        assert!(CaptureIdentityValidation::Matched(opaque.clone()).has_verified_pixels());
        assert!(!CaptureIdentityValidation::Matched(png(Vec::new())).has_verified_pixels());

        let fallback_calls = Cell::new(0u32);
        let got = capture_with_transparent_fallback(
            true,
            CaptureIdentityValidation::Matched(transparent.clone()),
            || {
                fallback_calls.set(fallback_calls.get() + 1);
                Ok(CaptureIdentityValidation::Matched(opaque.clone()))
            },
        )
        .expect("fallback succeeds");
        assert_eq!(fallback_calls.get(), 1);
        assert!(matches!(got, CaptureIdentityValidation::Matched(img) if img == opaque));

        // Opaque display-cropped frame does not invoke fallback.
        let got_opaque = capture_with_transparent_fallback(
            true,
            CaptureIdentityValidation::Matched(opaque.clone()),
            || panic!("opaque crop must not fall back"),
        )
        .expect("opaque returned directly");
        assert!(matches!(got_opaque, CaptureIdentityValidation::Matched(img) if img == opaque));

        // Already on desktopIndependentWindow: do not recurse on transparent frame.
        let got_non_crop = capture_with_transparent_fallback(
            false,
            CaptureIdentityValidation::Matched(transparent.clone()),
            || panic!("non-cropped plan must not fall back"),
        )
        .expect("non-cropped transparent returned directly");
        assert!(
            matches!(got_non_crop, CaptureIdentityValidation::Matched(img) if img == transparent)
        );

        // Identity change flows through to normal retry logic.
        let changed = WindowCaptureIdentity::new(
            WindowCaptureMode::Snapshot,
            10,
            0,
            true,
            CGRect::new(0.0, 0.0, 100.0, 100.0),
            WindowDisplayBinding {
                display_id: None,
                display_frame: None,
                point_pixel_scale: scale_to_bits(1.0),
            },
        );
        let got_changed = capture_with_transparent_fallback(
            true,
            CaptureIdentityValidation::Changed(changed),
            || panic!("identity change must not invoke transparent fallback"),
        )
        .expect("changed outcome preserved");
        assert!(matches!(got_changed, CaptureIdentityValidation::Changed(id) if id == changed));
    }

    #[test]
    fn window_capture_config_for_rect_sets_source_rect_without_cursor() {
        use screencapturekit::cg::CGRect;
        let crop = CGRect::new(408.0, 163.0, 448.0, 144.0);
        let config = window_capture_config_for_rect(896, 288, Some(crop));
        assert!(!config.shows_cursor());
        assert_eq!((config.width(), config.height()), (896, 288));
        let actual = config.source_rect();
        assert_eq!(
            (
                actual.origin.x,
                actual.origin.y,
                actual.size.width,
                actual.size.height
            ),
            (408.0, 163.0, 448.0, 144.0)
        );
    }

    /// Regression for trycua/cua#5476: with the pointer outside the window,
    /// a pointer-showing window capture came back scaled and offset while
    /// still sized like the window, so clicks aimed from it missed by ~37 px.
    #[test]
    fn window_capture_config_leaves_the_pointer_out_at_the_planned_size() {
        let config = window_capture_config(1240, 900);
        assert!(!config.shows_cursor());
        assert_eq!((config.width(), config.height()), (1240, 900));
    }

    fn backend_err(message: &str) -> BackendAttemptError {
        BackendAttemptError {
            outcome: CaptureAttemptOutcome::Error,
            error: anyhow::anyhow!("{message}"),
        }
    }

    fn generous_deadline() -> Instant {
        Instant::now() + Duration::from_secs(5)
    }

    #[test]
    fn off_space_window_uses_skylight_before_public_backends() {
        let public_calls = Cell::new(0u32);
        let outcome = capture_window_with_budget(
            7,
            true,
            generous_deadline(),
            |_, _| {
                public_calls.set(public_calls.get() + 1);
                Err(backend_err("sck must not run when SkyLight succeeds"))
            },
            |_, _| {
                public_calls.set(public_calls.get() + 1);
                Err(backend_err("shell must not run when SkyLight succeeds"))
            },
            |window_id, _| Ok(png(format!("sky-{window_id}").into_bytes())),
        );
        assert_eq!(outcome.result.unwrap(), png(b"sky-7".to_vec()));
        assert_eq!(outcome.backend, Some(CaptureBackend::Skylight));
        assert!(!outcome.timed_out);
        assert_eq!(public_calls.get(), 0);
    }

    #[test]
    fn off_space_skylight_failure_falls_back_to_public_backends() {
        let outcome = capture_window_with_budget(
            7,
            true,
            generous_deadline(),
            |_, _| Ok(png(b"public".to_vec())),
            |_, _| Err(backend_err("shell unused")),
            |_, _| Err(backend_err("SPI missing")),
        );
        assert_eq!(outcome.result.unwrap(), png(b"public".to_vec()));
        assert_eq!(outcome.backend, Some(CaptureBackend::Screencapturekit));

        let outcome = capture_window_with_budget(
            7,
            true,
            generous_deadline(),
            |_, _| Ok(png(b"public".to_vec())),
            |_, _| Err(backend_err("shell unused")),
            |_, _| Ok(png(Vec::new())),
        );
        assert_eq!(outcome.result.unwrap(), png(b"public".to_vec()));
        assert_eq!(outcome.attempts[0].outcome, CaptureAttemptOutcome::Empty);
        assert_eq!(outcome.attempts[1].outcome, CaptureAttemptOutcome::Ok);
    }

    #[test]
    fn on_space_window_uses_public_backends_and_skylight_last() {
        let sky_calls = Cell::new(0u32);
        let outcome = capture_window_with_budget(
            7,
            false,
            generous_deadline(),
            |_, _| Ok(png(b"public".to_vec())),
            |_, _| Err(backend_err("shell unused")),
            |_, _| {
                sky_calls.set(sky_calls.get() + 1);
                Ok(png(b"sky".to_vec()))
            },
        );
        assert_eq!(outcome.result.unwrap(), png(b"public".to_vec()));
        assert_eq!(
            sky_calls.get(),
            0,
            "SkyLight must not run when public capture works"
        );

        let outcome = capture_window_with_budget(
            7,
            false,
            generous_deadline(),
            |_, _| Err(backend_err("sck failed")),
            |_, _| Err(backend_err("shell failed")),
            |_, _| Ok(png(b"sky".to_vec())),
        );
        assert_eq!(outcome.result.unwrap(), png(b"sky".to_vec()));
        assert_eq!(outcome.backend, Some(CaptureBackend::Skylight));
    }

    #[test]
    fn space_route_errors_keep_every_backend_context() {
        let off = capture_window_with_budget(
            7,
            true,
            generous_deadline(),
            |_, _| Err(backend_err("sck denied")),
            |_, _| Err(backend_err("shell denied")),
            |_, _| Err(backend_err("sky denied")),
        );
        assert!(!off.timed_out);
        let msg = off.result.unwrap_err().to_string();
        assert!(
            msg.contains("another Space")
                && msg.contains("sky denied")
                && msg.contains("sck denied")
                && msg.contains("shell denied"),
            "{msg}"
        );

        let on = capture_window_with_budget(
            7,
            false,
            generous_deadline(),
            |_, _| Err(backend_err("sck denied")),
            |_, _| Err(backend_err("shell denied")),
            |_, _| Err(backend_err("sky denied")),
        );
        assert!(!on.timed_out);
        let msg = on.result.unwrap_err().to_string();
        assert!(
            msg.contains("sck denied")
                && msg.contains("shell denied")
                && msg.contains("sky denied"),
            "{msg}"
        );
    }

    #[test]
    fn unpremultiply_restores_straight_alpha_and_detects_blank() {
        let mut blank = vec![0u8; 16];
        assert!(
            !unpremultiply_rgba(&mut blank),
            "all-transparent image is blank"
        );

        // Opaque pixel unchanged; half-alpha premultiplied grey -> straight.
        let mut px = vec![10, 20, 30, 255, 64, 32, 0, 128];
        assert!(unpremultiply_rgba(&mut px));
        assert_eq!(&px[..4], &[10, 20, 30, 255]);
        assert_eq!(&px[4..], &[128, 64, 0, 128]);
    }

    #[test]
    fn core_cgimage_to_rgba_reads_pixels() {
        use core_graphics::base::{kCGBitmapByteOrder32Big, kCGImageAlphaPremultipliedLast};
        use core_graphics::color_space::CGColorSpace;
        use core_graphics::context::CGContext;

        let mut ctx = CGContext::create_bitmap_context(
            None,
            3,
            2,
            8,
            12,
            &CGColorSpace::create_device_rgb(),
            kCGImageAlphaPremultipliedLast | kCGBitmapByteOrder32Big,
        );
        ctx.data().copy_from_slice(&[255u8, 0, 0, 255].repeat(6));
        let image = ctx.create_image().expect("image from bitmap");
        let frame = core_cgimage_to_rgba(&image, "test").expect("read");
        assert_eq!((frame.width, frame.height), (3, 2));
        assert_eq!(frame.rgba, [255u8, 0, 0, 255].repeat(6));

        let mut clear = CGContext::create_bitmap_context(
            None,
            2,
            2,
            8,
            8,
            &CGColorSpace::create_device_rgb(),
            kCGImageAlphaPremultipliedLast | kCGBitmapByteOrder32Big,
        );
        clear.data().fill(0);
        let image = clear.create_image().expect("image from bitmap");
        let err = core_cgimage_to_rgba(&image, "test").expect_err("blank image fails");
        assert!(err.to_string().contains("fully transparent"), "{err}");
    }

    #[test]
    fn native_window_capture_short_circuits_shell_fallback() {
        let encoded = cua_driver_core::image_utils::encode_rgba_to_png(&[0, 0, 0, 255], 1, 1)
            .expect("encode 1x1 PNG");

        let native_calls = Rc::new(Cell::new(0u32));
        let fallback_calls = Rc::new(Cell::new(0u32));
        let native_window_id = Rc::new(Cell::new(None::<u32>));

        let native_calls_n = Rc::clone(&native_calls);
        let native_window_id_n = Rc::clone(&native_window_id);
        let png_n = encoded.clone();
        let fallback_calls_f = Rc::clone(&fallback_calls);

        let outcome = capture_window_with_budget(
            42,
            false,
            generous_deadline(),
            move |window_id, _| {
                native_calls_n.set(native_calls_n.get() + 1);
                native_window_id_n.set(Some(window_id));
                Ok(CapturedImage::Png(png_n.clone()))
            },
            move |_window_id, _| {
                fallback_calls_f.set(fallback_calls_f.get() + 1);
                Err(backend_err(
                    "shell fallback must not run when native succeeds",
                ))
            },
            |_, _| Err(backend_err("skylight must not run when native succeeds")),
        );

        assert_eq!(native_calls.get(), 1, "native backend called once");
        assert_eq!(
            native_window_id.get(),
            Some(42),
            "native backend receives window id 42"
        );
        assert_eq!(fallback_calls.get(), 0, "shell fallback must not run");
        assert_eq!(
            outcome.result.expect("native capture should succeed"),
            CapturedImage::Png(encoded),
            "helper returns native PNG bytes verbatim"
        );
    }

    #[test]
    fn empty_native_capture_uses_shell_fallback() {
        let outcome = capture_window_with_budget(
            42,
            false,
            generous_deadline(),
            |_, _| Ok(png(Vec::new())),
            |window_id, _| Ok(png(format!("fallback-{window_id}").into_bytes())),
            |_, _| Err(backend_err("skylight unused")),
        );

        assert_eq!(
            outcome
                .result
                .expect("empty native capture should fall back"),
            png(b"fallback-42".to_vec())
        );
        assert_eq!(outcome.backend, Some(CaptureBackend::Screencapture));
    }

    #[test]
    fn capture_error_preserves_native_and_fallback_contexts() {
        let error = capture_window_with_budget(
            42,
            false,
            generous_deadline(),
            |_, _| Err(backend_err("native denied")),
            |_, _| Err(backend_err("fallback denied")),
            |_, _| Err(backend_err("skylight denied")),
        )
        .result
        .expect_err("all capture backends should fail")
        .to_string();

        assert!(error.contains("native denied"), "{error}");
        assert!(error.contains("fallback denied"), "{error}");
        assert!(error.contains("skylight denied"), "{error}");
    }

    #[test]
    fn native_window_capture_cache_reuses_fresh_and_expires_stale_entries() {
        use std::time::{Duration, Instant};

        let t0 = Instant::now();
        let mut cache: TimedCache<u32, Arc<&'static str>> =
            TimedCache::new(Duration::from_secs(2), 4);

        let descriptor = Arc::new("descriptor");
        cache.insert_at(42, Arc::clone(&descriptor), t0);
        assert_eq!(cache.len(), 1);

        let fresh = cache
            .get_cloned_at(&42, t0 + Duration::from_millis(1500))
            .expect("fresh cache hit within TTL");
        assert!(
            Arc::ptr_eq(&fresh, &descriptor),
            "fresh hit must return the same Arc"
        );
        assert_eq!(cache.len(), 1);

        let stale = cache.get_cloned_at(&42, t0 + Duration::from_secs(2));
        assert!(stale.is_none(), "entry must expire at TTL");
        assert_eq!(cache.len(), 0, "stale entry must be removed on get");
    }

    #[test]
    fn native_window_capture_cache_purges_expired_before_capacity_eviction() {
        let t0 = Instant::now();
        let mut cache = TimedCache::new(Duration::from_secs(2), 2);
        cache.insert_at(1, "expired", t0);
        cache.insert_at(2, "fresh", t0 + Duration::from_millis(1500));

        cache.insert_at(3, "new", t0 + Duration::from_secs(2));

        assert_eq!(cache.len(), 2);
        assert!(cache
            .get_cloned_at(&1, t0 + Duration::from_secs(2))
            .is_none());
        assert_eq!(
            cache.get_cloned_at(&2, t0 + Duration::from_secs(2)),
            Some("fresh")
        );
        assert_eq!(
            cache.get_cloned_at(&3, t0 + Duration::from_secs(2)),
            Some("new")
        );
    }

    #[test]
    fn native_window_capture_cache_remove_if_does_not_remove_replacement() {
        let t0 = Instant::now();
        let mut cache = TimedCache::new(Duration::from_secs(2), 2);
        let old = Arc::new("old");
        let replacement = Arc::new("replacement");
        cache.insert_at(42, Arc::clone(&old), t0);
        cache.insert_at(42, Arc::clone(&replacement), t0);

        assert!(!cache.remove_if(&42, |stored| Arc::ptr_eq(stored, &old)));
        let stored = cache
            .get_cloned_at(&42, t0)
            .expect("replacement remains cached");
        assert!(Arc::ptr_eq(&stored, &replacement));
    }

    #[test]
    fn post_capture_identity_change_never_returns_stale_bytes() {
        use screencapturekit::cg::CGRect;
        let display = WindowDisplayBinding {
            display_id: Some(1),
            display_frame: Some(RectBits::from_cg_rect(CGRect::new(
                0.0, 0.0, 1920.0, 1080.0,
            ))),
            point_pixel_scale: scale_to_bits(2.0),
        };
        let before = WindowCaptureIdentity::new(
            WindowCaptureMode::Snapshot,
            10,
            0,
            true,
            CGRect::new(1.0, 2.0, 800.0, 600.0),
            display,
        );
        let after = WindowCaptureIdentity::new(
            WindowCaptureMode::Snapshot,
            10,
            0,
            true,
            CGRect::new(5.0, 2.0, 800.0, 600.0),
            display,
        );

        let outcome =
            capture_then_validate_identity(before, || Ok(png(vec![1, 2, 3])), || Ok(after))
                .expect("capture and identity read succeed");

        assert!(!outcome.has_verified_pixels());
        assert!(matches!(
            outcome,
            CaptureIdentityValidation::Changed(identity) if identity == after
        ));
    }

    #[test]
    fn native_capture_gate_allows_only_one_worker_until_permit_drops() {
        static GATE: NativeCaptureGate = NativeCaptureGate::new();

        let permit = GATE.try_acquire().expect("first worker acquires gate");
        assert!(
            matches!(GATE.try_acquire(), Err(NativeCaptureState::InFlight { .. })),
            "a second worker must fall back while the first is active"
        );

        drop(permit);
        assert!(
            GATE.try_acquire().is_ok(),
            "gate reopens only when the worker-owned permit drops"
        );
    }

    #[test]
    fn late_timeout_cannot_mark_a_newer_permit_stalled() {
        static GATE: NativeCaptureGate = NativeCaptureGate::new();

        let stale_ticket = GATE.try_acquire().expect("first permit").ticket;
        let current = GATE.try_acquire().expect("gate idle after drop");
        GATE.mark_stalled(stale_ticket);
        assert_eq!(
            *GATE.lock(),
            NativeCaptureState::InFlight {
                ticket: current.ticket
            }
        );
    }

    #[test]
    fn pooled_native_worker_returns_work_result_and_error() {
        static GATE: NativeCaptureGate = NativeCaptureGate::new();

        let ok = run_native_capture_worker(&GATE, Duration::from_secs(5), || Ok(7u8));
        assert_eq!(ok.expect("work result flows through the pooled worker"), 7);

        let err: anyhow::Result<u8> =
            run_native_capture_worker(&GATE, Duration::from_secs(5), || {
                Err(anyhow::anyhow!("boom"))
            });
        assert!(err
            .expect_err("work error flows through")
            .to_string()
            .contains("boom"));
    }

    #[test]
    fn timed_out_native_worker_blocks_replacement_until_original_returns() {
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

        static GATE: NativeCaptureGate = NativeCaptureGate::new();
        static SPAWNED_WORK: AtomicUsize = AtomicUsize::new(0);
        let (started_sender, started_receiver) = mpsc::channel();
        let (release_sender, release_receiver) = mpsc::channel();

        let first_caller = std::thread::spawn(move || {
            run_native_capture_worker(&GATE, Duration::from_millis(10), move || {
                SPAWNED_WORK.fetch_add(1, AtomicOrdering::SeqCst);
                started_sender.send(()).expect("worker reports it started");
                release_receiver
                    .recv()
                    .expect("test releases stalled worker");
                Ok(1u8)
            })
        });
        started_receiver
            .recv()
            .expect("first worker starts before its timeout is observed");
        let first = first_caller.join().expect("first caller joins");
        assert!(first
            .expect_err("stalled worker times out")
            .to_string()
            .contains("timed out"));

        let second = run_native_capture_worker(&GATE, Duration::from_secs(1), || {
            SPAWNED_WORK.fetch_add(1, AtomicOrdering::SeqCst);
            Ok(2u8)
        });
        assert!(second
            .expect_err("replacement is refused while original remains blocked")
            .to_string()
            .contains("timed-out ScreenCaptureKit worker is still blocked"));
        assert_eq!(
            SPAWNED_WORK.load(AtomicOrdering::SeqCst),
            1,
            "refused replacement must not spawn"
        );

        release_sender.send(()).expect("release original worker");
        let deadline = Instant::now() + Duration::from_secs(1);
        while *GATE.lock() != NativeCaptureState::Idle && Instant::now() < deadline {
            std::thread::yield_now();
        }
        assert_eq!(*GATE.lock(), NativeCaptureState::Idle);

        assert_eq!(
            run_native_capture_worker(&GATE, Duration::from_secs(1), || {
                SPAWNED_WORK.fetch_add(1, AtomicOrdering::SeqCst);
                Ok(3u8)
            })
            .expect("gate reopens after original worker returns"),
            3
        );
        assert_eq!(SPAWNED_WORK.load(AtomicOrdering::SeqCst), 2);
    }

    #[test]
    fn unified_deadline_stops_fallback_chain_and_marks_timed_out() {
        let shell_calls = Cell::new(0u32);
        let sky_calls = Cell::new(0u32);
        let outer_deadline = Instant::now() + Duration::from_millis(60);

        let outcome = capture_window_with_budget(
            9,
            false,
            outer_deadline,
            |_, _| {
                if let Some(remaining) = remaining_budget(outer_deadline) {
                    std::thread::sleep(remaining + Duration::from_millis(15));
                }
                Err(BackendAttemptError {
                    outcome: CaptureAttemptOutcome::Timeout,
                    error: anyhow::anyhow!("ScreenCaptureKit timed out"),
                })
            },
            |_, _| {
                shell_calls.set(shell_calls.get() + 1);
                Err(backend_err("shell must not start after deadline"))
            },
            |_, _| {
                sky_calls.set(sky_calls.get() + 1);
                Err(backend_err("skylight must not start after deadline"))
            },
        );

        assert!(outcome.result.is_err());
        assert!(outcome.timed_out);
        assert_eq!(outcome.backend, None);
        assert_eq!(shell_calls.get(), 0);
        assert_eq!(sky_calls.get(), 0);
        assert_eq!(outcome.attempts.len(), 3);
        assert_eq!(outcome.attempts[0].outcome, CaptureAttemptOutcome::Timeout);
        assert_eq!(
            outcome.attempts[1].outcome,
            CaptureAttemptOutcome::SkippedBudget
        );
        assert_eq!(
            outcome.attempts[2].outcome,
            CaptureAttemptOutcome::SkippedBudget
        );
    }

    #[test]
    fn backend_deadline_reserves_fallback_budget_and_grants_full_slice_to_last_backend() {
        let now = Instant::now();
        let ms = |n| Duration::from_millis(n);

        // On-space with default 5 s budget and shell enabled:
        // SCK gets 70% (3.5 s), shell keeps 1 s for SkyLight (500 ms), SkyLight gets all 1 s.
        let sck_on = backend_deadline(
            CaptureBackend::Screencapturekit,
            now,
            ms(5_000),
            &[CaptureBackend::Screencapture, CaptureBackend::Skylight],
            false,
        );
        assert_eq!(sck_on.duration_since(now), ms(3_500));

        let shell_on = backend_deadline(
            CaptureBackend::Screencapture,
            now,
            ms(1_500),
            &[CaptureBackend::Skylight],
            false,
        );
        assert_eq!(shell_on.duration_since(now), ms(500));

        // If SCK failed immediately with full 5 s left, shell gets 4 s while reserving 1 s for SkyLight.
        let shell_full = backend_deadline(
            CaptureBackend::Screencapture,
            now,
            ms(5_000),
            &[CaptureBackend::Skylight],
            false,
        );
        assert_eq!(shell_full.duration_since(now), ms(4_000));

        // With shell disabled on-space, SCK still caps at 70% because SkyLight follows,
        // so SkyLight receives the remaining 30% (1.5 s of a 5 s budget).
        let sck_on_no_shell = backend_deadline(
            CaptureBackend::Screencapturekit,
            now,
            ms(5_000),
            &[CaptureBackend::Screencapture, CaptureBackend::Skylight],
            true,
        );
        assert_eq!(sck_on_no_shell.duration_since(now), ms(3_500));

        // Final backend receives 100% of remaining budget.
        let sky_last = backend_deadline(CaptureBackend::Skylight, now, ms(1_000), &[], false);
        assert_eq!(sky_last.duration_since(now), ms(1_000));

        // Smaller deadlines still split proportionally without starving fallbacks.
        let sck_small = backend_deadline(
            CaptureBackend::Screencapturekit,
            now,
            ms(500),
            &[CaptureBackend::Screencapture, CaptureBackend::Skylight],
            false,
        );
        assert_eq!(sck_small.duration_since(now), ms(350));

        let shell_small = backend_deadline(
            CaptureBackend::Screencapture,
            now,
            ms(270),
            &[CaptureBackend::Skylight],
            false,
        );
        assert_eq!(shell_small.duration_since(now), ms(90));

        // Off-space order: [Skylight, SCK, Screencapture].
        // When shell is enabled, SCK reserves 30% for it; when shell is disabled, SCK is last and gets 100%.
        let sck_off_with_shell = backend_deadline(
            CaptureBackend::Screencapturekit,
            now,
            ms(1_500),
            &[CaptureBackend::Screencapture],
            false,
        );
        assert_eq!(sck_off_with_shell.duration_since(now), ms(1_050));

        let sck_off_no_shell = backend_deadline(
            CaptureBackend::Screencapturekit,
            now,
            ms(1_500),
            &[CaptureBackend::Screencapture],
            true,
        );
        assert_eq!(sck_off_no_shell.duration_since(now), ms(1_500));
    }

    #[test]
    fn sck_and_shell_timeouts_still_leave_budget_for_skylight_fallback() {
        let sky_remaining_ms = Cell::new(0u128);
        let started = Instant::now();
        let clock = Cell::new(started);
        let outer_deadline = started + Duration::from_millis(600);

        let outcome = capture_window_with_clock(
            11,
            false,
            false,
            outer_deadline,
            || clock.get(),
            |_, attempt_deadline| {
                clock.set(clock.get().max(attempt_deadline));
                Err(BackendAttemptError {
                    outcome: CaptureAttemptOutcome::Timeout,
                    error: anyhow::anyhow!("ScreenCaptureKit timed out at share"),
                })
            },
            |_, attempt_deadline| {
                clock.set(clock.get().max(attempt_deadline));
                Err(BackendAttemptError {
                    outcome: CaptureAttemptOutcome::Timeout,
                    error: anyhow::anyhow!("screencapture timed out at share"),
                })
            },
            |window_id, attempt_deadline| {
                sky_remaining_ms.set(
                    remaining_budget_at(attempt_deadline, clock.get())
                        .unwrap_or(Duration::ZERO)
                        .as_millis(),
                );
                Ok(png(format!("sky-{window_id}").into_bytes()))
            },
        );

        assert_eq!(outcome.result.unwrap(), png(b"sky-11".to_vec()));
        assert_eq!(outcome.backend, Some(CaptureBackend::Skylight));
        assert!(!outcome.timed_out);
        assert!(
            sky_remaining_ms.get() > 0,
            "SkyLight must receive positive remaining budget after SCK and shell time out"
        );
        assert_eq!(outcome.attempts.len(), 3);
        assert_eq!(outcome.attempts[0].outcome, CaptureAttemptOutcome::Timeout);
        assert_eq!(outcome.attempts[1].outcome, CaptureAttemptOutcome::Timeout);
        assert_eq!(outcome.attempts[2].outcome, CaptureAttemptOutcome::Ok);
        assert!(
            clock.get() < outer_deadline,
            "bounded fallback chain overran: {:?} >= {:?}",
            clock.get().saturating_duration_since(started),
            outer_deadline.duration_since(started),
        );
    }

    #[test]
    fn subprocess_timeout_kills_and_reaps_child_at_deadline() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pid_file = dir.path().join("child.pid");
        let stderr_file = dir.path().join("stderr.txt");
        let mut command = Command::new("/bin/sh");
        command.args([
            "-c",
            "printf '%s' \"$$\" > \"$1\"; exec /bin/sleep 60",
            "sh",
            pid_file.to_str().expect("utf-8 pid path"),
        ]);

        let started = Instant::now();
        let err = run_command_with_deadline(
            &mut command,
            &stderr_file,
            started + Duration::from_millis(300),
        )
        .expect_err("hung subprocess must time out");
        assert!(matches!(err, SubprocessError::TimedOut { .. }), "{err:?}");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "timeout returned too late: {:?}",
            started.elapsed()
        );

        let pid_text = std::fs::read_to_string(&pid_file).expect("child recorded its pid");
        let pid: libc::pid_t = pid_text.trim().parse().expect("numeric pid");
        // SAFETY: `kill(pid, 0)` only checks process existence without sending a signal.
        let rc = unsafe { libc::kill(pid, 0) };
        let errno = std::io::Error::last_os_error().raw_os_error();
        assert_eq!(rc, -1, "timed-out child {pid} must be terminated");
        assert_eq!(
            errno,
            Some(libc::ESRCH),
            "timed-out child {pid} must be reaped (not a zombie)"
        );
    }

    #[test]
    fn subprocess_deadline_returns_exit_status_and_stderr_when_fast() {
        let dir = tempfile::tempdir().expect("tempdir");
        let stderr_file = dir.path().join("stderr.txt");

        let mut ok_cmd = Command::new("/usr/bin/true");
        let status = run_command_with_deadline(&mut ok_cmd, &stderr_file, generous_deadline())
            .expect("true completes within deadline");
        assert!(status.success());

        let mut fail_cmd = Command::new("/bin/sh");
        fail_cmd.args(["-c", "echo capture-failed >&2; exit 2"]);
        let status = run_command_with_deadline(&mut fail_cmd, &stderr_file, generous_deadline())
            .expect("failing command returns status");
        assert_eq!(status.code(), Some(2));
        assert_eq!(read_trimmed_stderr(&stderr_file), "capture-failed");
    }

    #[test]
    fn blocked_skylight_worker_returns_at_budget_and_holds_one_thread() {
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

        static GATE: NativeCaptureGate = NativeCaptureGate::new();
        static SPAWNED: AtomicUsize = AtomicUsize::new(0);
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();

        let started = Instant::now();
        let first = run_bounded_worker(
            &GATE,
            "test-skylight-worker",
            "SkyLight",
            Duration::from_millis(50),
            move || {
                SPAWNED.fetch_add(1, AtomicOrdering::SeqCst);
                let _ = started_tx.send(());
                let _ = release_rx.recv();
                Ok(1u8)
            },
        );
        started_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(matches!(first, Err(NativeWorkerError::TimedOut(_))));
        assert!(started.elapsed() < Duration::from_secs(2));

        let second = run_bounded_worker(
            &GATE,
            "test-skylight-worker",
            "SkyLight",
            Duration::from_secs(1),
            || {
                SPAWNED.fetch_add(1, AtomicOrdering::SeqCst);
                Ok(2u8)
            },
        );
        assert!(matches!(second, Err(NativeWorkerError::Stalled(_))));
        assert_eq!(SPAWNED.load(AtomicOrdering::SeqCst), 1);

        let _ = release_tx.send(());
        let deadline = Instant::now() + Duration::from_secs(1);
        while *GATE.lock() != NativeCaptureState::Idle && Instant::now() < deadline {
            std::thread::yield_now();
        }
        assert_eq!(*GATE.lock(), NativeCaptureState::Idle);
    }

    #[test]
    fn capture_warmup_transitions_only_after_completed_probe() {
        static WARMUP: CaptureWarmup = CaptureWarmup::new();
        let probe_calls = Arc::new(AtomicU64::new(0));

        assert!(!WARMUP.readiness().ready);
        assert_eq!(WARMUP.readiness().reason.as_deref(), Some("not_started"));

        // Missing Screen Recording skips without invoking the probe.
        assert!(WARMUP.begin());
        let calls = Arc::clone(&probe_calls);
        WARMUP.run_with(
            || false,
            || true,
            move || {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(true)
            },
        );
        assert!(!WARMUP.readiness().ready);
        assert_eq!(
            WARMUP.readiness().reason.as_deref(),
            Some("screen_recording_not_granted")
        );
        assert_eq!(probe_calls.load(Ordering::SeqCst), 0);

        // Missing direct-capture consent skips without invoking the probe.
        assert!(WARMUP.begin());
        let calls = Arc::clone(&probe_calls);
        WARMUP.run_with(
            || true,
            || false,
            move || {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(true)
            },
        );
        assert!(!WARMUP.readiness().ready);
        assert_eq!(
            WARMUP.readiness().reason.as_deref(),
            Some("direct_capture_consent_not_recorded")
        );
        assert_eq!(probe_calls.load(Ordering::SeqCst), 0);

        // Failed probe keeps ready=false and records the reason.
        assert!(WARMUP.begin());
        WARMUP.run_with(|| true, || true, || Ok(false));
        assert!(!WARMUP.readiness().ready);
        assert_eq!(
            WARMUP.readiness().reason.as_deref(),
            Some("probe_returned_no_frame")
        );

        // Timed-out probe keeps ready=false and records the reason.
        assert!(WARMUP.begin());
        WARMUP.run_with(|| true, || true, || Err("probe_timed_out"));
        assert!(!WARMUP.readiness().ready);
        assert_eq!(
            WARMUP.readiness().reason.as_deref(),
            Some("probe_timed_out")
        );

        // Async warm-up is non-blocking, deduplicated while warming, and flips
        // to ready=true only after the probe returns Ok(true).
        let (entered_tx, entered_rx) = mpsc::channel();
        let (finish_tx, finish_rx) = mpsc::channel();
        let calls = Arc::clone(&probe_calls);
        assert!(WARMUP.start_async(
            || true,
            || true,
            move || {
                calls.fetch_add(1, Ordering::SeqCst);
                let _ = entered_tx.send(());
                let _ = finish_rx.recv();
                Ok(true)
            },
        ));
        entered_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(!WARMUP.readiness().ready);
        assert_eq!(WARMUP.readiness().reason.as_deref(), Some("warming"));
        assert!(!WARMUP.start_async(|| true, || true, || Ok(true)));

        let _ = finish_tx.send(());
        let deadline = Instant::now() + Duration::from_secs(1);
        while !WARMUP.readiness().ready && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        let readiness = WARMUP.readiness();
        assert!(readiness.ready);
        assert_eq!(readiness.reason, None);
        assert!(readiness.warmup_ms.is_some());
        assert_eq!(probe_calls.load(Ordering::SeqCst), 1);

        // Once ready, subsequent start_async calls are no-ops.
        assert!(!WARMUP.start_async(|| true, || true, || Ok(false)));
        assert!(WARMUP.readiness().ready);
    }

    #[allow(clippy::too_many_arguments)]
    fn test_display_identity(
        display_id: u32,
        x: f64,
        y: f64,
        width: f64,
        height: f64,
        pixels_wide: u64,
        pixels_high: u64,
        scale: f32,
    ) -> DisplayCaptureIdentity {
        DisplayCaptureIdentity::new(
            display_id,
            RectBits {
                x: f64_bits(x),
                y: f64_bits(y),
                width: f64_bits(width),
                height: f64_bits(height),
            },
            pixels_wide,
            pixels_high,
            scale,
        )
    }

    fn test_display_handles(
        display: u32,
        overlay: Option<(u32, u32)>,
    ) -> CachedMainDisplayHandles<u32, u32> {
        CachedMainDisplayHandles {
            display: Arc::new(display),
            overlay: overlay.map(|(wid, handle)| (wid, Arc::new(handle))),
        }
    }

    #[test]
    fn main_display_cache_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<screencapturekit::shareable_content::SCDisplay>();
        assert_send_sync::<screencapturekit::shareable_content::SCWindow>();
        assert_send_sync::<Mutex<MainDisplaySckCache>>();
    }

    #[test]
    fn window_plan_cache_ttl_is_fifteen_seconds() {
        assert_eq!(WINDOW_PLAN_CACHE_TTL, Duration::from_secs(15));
        let t0 = Instant::now();
        let mut cache = TimedCache::new(WINDOW_PLAN_CACHE_TTL, WINDOW_PLAN_CACHE_CAPACITY);
        cache.insert_at(7u32, "plan", t0);
        assert_eq!(
            cache.get_cloned_at(&7, t0 + Duration::from_secs(14)),
            Some("plan")
        );
        assert_eq!(
            cache.get_cloned_at(&7, t0 + Duration::from_millis(14_999)),
            Some("plan")
        );
        assert_eq!(cache.get_cloned_at(&7, t0 + Duration::from_secs(15)), None);
        assert_eq!(cache.len(), 0);
    }

    #[test]
    fn main_display_cache_reuses_handle_within_ttl() {
        let t0 = Instant::now();
        let clock = Cell::new(t0);
        let cache: Mutex<MainDisplayCache<u32, u32>> =
            Mutex::new(MainDisplayCache::new(DISPLAY_HANDLE_CACHE_TTL));
        let id = test_display_identity(1, 0.0, 0.0, 1600.0, 1200.0, 1600, 1200, 1.0);
        let id_neg_zero = test_display_identity(1, -0.0, -0.0, 1600.0, 1200.0, 1600, 1200, 1.0);
        let fetches = Cell::new(0u32);
        let captures = Cell::new(0u32);

        let first = capture_with_display_cache(
            &cache,
            None,
            clock.get() + Duration::from_secs(5),
            || clock.get(),
            || id,
            |_| panic!("ownership check must not run without an excluded overlay"),
            |_, overlay_id| {
                assert_eq!(overlay_id, None);
                let next = fetches.get() + 1;
                fetches.set(next);
                Ok(test_display_handles(next, None))
            },
            |display, overlay| {
                assert_eq!(overlay, None);
                captures.set(captures.get() + 1);
                Ok(*display)
            },
            |handles| {
                assert!(
                    cache.try_lock().is_ok(),
                    "handle release must run outside the cache lock"
                );
                drop(handles);
            },
        )
        .expect("initial capture succeeds");
        assert_eq!(first, 1);
        assert_eq!(fetches.get(), 1);
        assert_eq!(captures.get(), 1);

        // Just before the 15 s TTL (and with -0.0 bounds), reuse the cached handle.
        clock.set(t0 + DISPLAY_HANDLE_CACHE_TTL - Duration::from_millis(1));
        let second = capture_with_display_cache(
            &cache,
            None,
            clock.get() + Duration::from_secs(5),
            || clock.get(),
            || id_neg_zero,
            |_| panic!("ownership check must not run without an excluded overlay"),
            |_, _| anyhow::bail!("cache hit must skip SCShareableContent fetch"),
            |display, overlay| {
                assert_eq!(overlay, None);
                captures.set(captures.get() + 1);
                Ok(*display)
            },
            |handles| {
                assert!(cache.try_lock().is_ok());
                drop(handles);
            },
        )
        .expect("warm cache hit succeeds");
        assert_eq!(second, 1);
        assert_eq!(fetches.get(), 1);
        assert_eq!(captures.get(), 2);
    }

    #[test]
    fn main_display_cache_reuses_overlay_handle_when_owned_by_self() {
        let t0 = Instant::now();
        let clock = Cell::new(t0);
        let cache: Mutex<MainDisplayCache<u32, u32>> =
            Mutex::new(MainDisplayCache::new(DISPLAY_HANDLE_CACHE_TTL));
        let id = test_display_identity(1, 0.0, 0.0, 1600.0, 1200.0, 1600, 1200, 2.0);
        let fetches = Cell::new(0u32);
        let ownership_checks = Cell::new(0u32);

        let first = capture_with_display_cache(
            &cache,
            Some(42),
            clock.get() + Duration::from_secs(5),
            || clock.get(),
            || id,
            |wid| {
                assert_eq!(wid, 42);
                assert!(
                    cache.try_lock().is_ok(),
                    "overlay ownership check must run outside the cache lock"
                );
                ownership_checks.set(ownership_checks.get() + 1);
                true
            },
            |_, overlay_id| {
                assert_eq!(overlay_id, Some(42));
                let next = fetches.get() + 1;
                fetches.set(next);
                Ok(test_display_handles(next, Some((42, 100 + next))))
            },
            |display, overlay| Ok((*display, overlay.copied())),
            |handles| {
                assert!(cache.try_lock().is_ok());
                drop(handles);
            },
        )
        .expect("initial overlay capture succeeds");
        assert_eq!(first, (1, Some(101)));
        assert_eq!(fetches.get(), 1);
        let checks_after_seed = ownership_checks.get();

        clock.set(t0 + Duration::from_secs(10));
        let second = capture_with_display_cache(
            &cache,
            Some(42),
            clock.get() + Duration::from_secs(5),
            || clock.get(),
            || id,
            |wid| {
                assert_eq!(wid, 42);
                assert!(cache.try_lock().is_ok());
                ownership_checks.set(ownership_checks.get() + 1);
                true
            },
            |_, _| anyhow::bail!("warm overlay hit must skip SCShareableContent fetch"),
            |display, overlay| Ok((*display, overlay.copied())),
            |handles| {
                assert!(cache.try_lock().is_ok());
                drop(handles);
            },
        )
        .expect("warm overlay hit succeeds");
        assert_eq!(second, (1, Some(101)));
        assert_eq!(fetches.get(), 1);
        assert_eq!(
            ownership_checks.get(),
            checks_after_seed + 1,
            "warm overlay hit must verify owner PID before reusing cached SCWindow"
        );
    }

    #[test]
    fn main_display_cache_invalidates_on_overlay_id_change() {
        let t0 = Instant::now();
        let cache: Mutex<MainDisplayCache<u32, u32>> =
            Mutex::new(MainDisplayCache::new(DISPLAY_HANDLE_CACHE_TTL));
        let id = test_display_identity(1, 0.0, 0.0, 1600.0, 1200.0, 1600, 1200, 1.0);
        let next_gen = Cell::new(0u32);
        let dropped = std::cell::RefCell::new(Vec::<(u32, Option<u32>)>::new());

        let run = |overlay_id: Option<u32>| {
            capture_with_display_cache(
                &cache,
                overlay_id,
                t0 + Duration::from_secs(5),
                || t0,
                || id,
                |_| true,
                |_, requested_overlay| {
                    assert_eq!(requested_overlay, overlay_id);
                    let g = next_gen.get() + 1;
                    next_gen.set(g);
                    Ok(test_display_handles(
                        g,
                        requested_overlay.map(|wid| (wid, 100 + g)),
                    ))
                },
                |display, overlay| Ok((*display, overlay.copied())),
                |handles| {
                    assert!(cache.try_lock().is_ok());
                    let display_dropped = Arc::strong_count(&handles.display) == 1;
                    let overlay_dropped = handles
                        .overlay
                        .as_ref()
                        .filter(|(_, win)| Arc::strong_count(win) == 1)
                        .map(|(_, win)| **win);
                    if display_dropped || overlay_dropped.is_some() {
                        dropped
                            .borrow_mut()
                            .push((*handles.display, overlay_dropped));
                    }
                    drop(handles);
                },
            )
            .expect("capture succeeds")
        };

        assert_eq!(run(Some(42)), (1, Some(101)));
        assert_eq!(run(Some(42)), (1, Some(101)));
        assert_eq!(run(Some(43)), (2, Some(102)));
        assert!(dropped.borrow().contains(&(1, Some(101))));

        // Switching from Some(43) to None evicts and releases both handles.
        assert_eq!(run(None), (3, None));
        assert!(dropped.borrow().contains(&(2, Some(102))));

        // Switching from None back to Some(42) re-enumerates both handles.
        assert_eq!(run(Some(42)), (4, Some(104)));
        assert!(dropped.borrow().contains(&(3, None)));
        assert_eq!(next_gen.get(), 4);
    }

    #[test]
    fn main_display_cache_invalidates_overlay_on_foreign_or_missing_pid() {
        let self_window = crate::windows::WindowDescription {
            window_id: 42,
            pid: 1234,
            app_name: String::new(),
            title: String::new(),
            bounds: crate::windows::WindowBounds {
                x: 0.0,
                y: 0.0,
                width: 32.0,
                height: 32.0,
            },
            layer: 0,
            is_on_screen: true,
            alpha: 1.0,
        };
        let mut foreign_window = self_window.clone();
        foreign_window.pid = 9999;
        assert!(window_owned_by_pid(Some(self_window.clone()), Some(1234)));
        assert!(!window_owned_by_pid(Some(foreign_window), Some(1234)));
        assert!(!window_owned_by_pid(None, Some(1234)));
        assert!(!window_owned_by_pid(Some(self_window), None));

        let t0 = Instant::now();
        let cache: Mutex<MainDisplayCache<u32, u32>> =
            Mutex::new(MainDisplayCache::new(DISPLAY_HANDLE_CACHE_TTL));
        let id = test_display_identity(1, 0.0, 0.0, 1600.0, 1200.0, 1600, 1200, 1.0);
        let owned = Cell::new(true);
        let fetches = Cell::new(0u32);
        let dropped = std::cell::RefCell::new(Vec::<(u32, Option<u32>)>::new());

        let run = || {
            capture_with_display_cache(
                &cache,
                Some(42),
                t0 + Duration::from_secs(5),
                || t0,
                || id,
                |wid| {
                    assert_eq!(wid, 42);
                    assert!(cache.try_lock().is_ok());
                    owned.get()
                },
                |_, overlay_id| {
                    let next = fetches.get() + 1;
                    fetches.set(next);
                    Ok(test_display_handles(
                        next,
                        overlay_id.map(|wid| (wid, 200 + next)),
                    ))
                },
                |display, overlay| Ok((*display, overlay.copied())),
                |handles| {
                    assert!(cache.try_lock().is_ok());
                    let display_dropped = Arc::strong_count(&handles.display) == 1;
                    let overlay_dropped = handles
                        .overlay
                        .as_ref()
                        .filter(|(_, win)| Arc::strong_count(win) == 1)
                        .map(|(_, win)| **win);
                    if display_dropped || overlay_dropped.is_some() {
                        dropped
                            .borrow_mut()
                            .push((*handles.display, overlay_dropped));
                    }
                    drop(handles);
                },
            )
            .expect("capture succeeds")
        };

        assert_eq!(run(), (1, Some(201)));
        assert_eq!(fetches.get(), 1);

        // Recycled/foreign PID or missing window invalidates and re-enumerates,
        // and does not re-cache while ownership remains false.
        owned.set(false);
        assert_eq!(run(), (2, Some(202)));
        assert_eq!(fetches.get(), 2);
        assert!(dropped.borrow().contains(&(1, Some(201))));
        assert!(dropped.borrow().contains(&(2, Some(202))));
        assert!(cache.lock().unwrap().is_empty());

        // Once owned again, a fresh enumeration populates the cache.
        owned.set(true);
        assert_eq!(run(), (3, Some(203)));
        assert_eq!(run(), (3, Some(203)));
        assert_eq!(fetches.get(), 3);
    }

    #[test]
    fn main_display_cache_invalidates_on_display_id_or_geometry_change() {
        let t0 = Instant::now();
        let cache: Mutex<MainDisplayCache<u32, u32>> =
            Mutex::new(MainDisplayCache::new(DISPLAY_HANDLE_CACHE_TTL));
        let base = test_display_identity(1, 0.0, 0.0, 1600.0, 1200.0, 1600, 1200, 1.0);
        let variants = [
            test_display_identity(2, 0.0, 0.0, 1600.0, 1200.0, 1600, 1200, 1.0), // display_id
            test_display_identity(1, 100.0, 0.0, 1600.0, 1200.0, 1600, 1200, 1.0), // origin x
            test_display_identity(1, 0.0, 50.0, 1600.0, 1200.0, 1600, 1200, 1.0), // origin y
            test_display_identity(1, 0.0, 0.0, 1920.0, 1200.0, 1600, 1200, 1.0), // bounds width
            test_display_identity(1, 0.0, 0.0, 1600.0, 1080.0, 1600, 1200, 1.0), // bounds height
            test_display_identity(1, 0.0, 0.0, 1600.0, 1200.0, 3200, 1200, 1.0), // pixels_wide
            test_display_identity(1, 0.0, 0.0, 1600.0, 1200.0, 1600, 2400, 1.0), // pixels_high
            test_display_identity(1, 0.0, 0.0, 1600.0, 1200.0, 1600, 1200, 2.0), // backing scale
        ];

        let next_handle = Cell::new(0u32);
        let dropped_ids = std::cell::RefCell::new(Vec::<u32>::new());
        let run = |identity: DisplayCaptureIdentity| {
            capture_with_display_cache(
                &cache,
                None,
                t0 + Duration::from_secs(5),
                || t0,
                || identity,
                |_| true,
                |requested, _| {
                    assert_eq!(requested, identity);
                    let id = next_handle.get() + 1;
                    next_handle.set(id);
                    Ok(test_display_handles(id, None))
                },
                |display, _| Ok(*display),
                |handles| {
                    assert!(cache.try_lock().is_ok());
                    if Arc::strong_count(&handles.display) == 1 {
                        dropped_ids.borrow_mut().push(*handles.display);
                    }
                    drop(handles);
                },
            )
            .expect("capture succeeds")
        };

        for variant in variants {
            let first = run(base);
            assert_eq!(run(base), first, "matching identity stays cached");
            let changed = run(variant);
            assert_eq!(changed, first + 1, "changed identity must refetch");
            assert!(
                dropped_ids.borrow().contains(&first),
                "stale handle must be evicted and released immediately on mismatch"
            );
            // Switching back to `base` within TTL must also refetch because the
            // single slot dropped `first` on the reconfiguration.
            let back = run(base);
            assert_eq!(back, changed + 1);
            let _ = cache.lock().unwrap().clear();
        }
    }

    #[test]
    fn main_display_cache_refetches_on_ttl_expiry() {
        let t0 = Instant::now();
        let clock = Cell::new(t0);
        let cache: Mutex<MainDisplayCache<u32, u32>> =
            Mutex::new(MainDisplayCache::new(DISPLAY_HANDLE_CACHE_TTL));
        let id = test_display_identity(1, 0.0, 0.0, 1600.0, 1200.0, 1600, 1200, 1.0);
        let fetches = Cell::new(0u32);
        let fully_dropped = std::cell::RefCell::new(Vec::<u32>::new());

        let run = |now: Instant| {
            clock.set(now);
            capture_with_display_cache(
                &cache,
                None,
                now + Duration::from_secs(5),
                || clock.get(),
                || id,
                |_| true,
                |_, _| {
                    let next = fetches.get() + 1;
                    fetches.set(next);
                    Ok(test_display_handles(next, None))
                },
                |display, _| Ok(*display),
                |handles| {
                    assert!(cache.try_lock().is_ok());
                    if Arc::strong_count(&handles.display) == 1 {
                        fully_dropped.borrow_mut().push(*handles.display);
                    }
                    drop(handles);
                },
            )
            .expect("capture succeeds")
        };

        assert_eq!(run(t0), 1);
        assert_eq!(run(t0 + Duration::from_secs(14)), 1);
        assert_eq!(fetches.get(), 1);
        assert!(fully_dropped.borrow().is_empty());

        // Exact TTL boundary expires, evicts handle 1, and fetches handle 2.
        assert_eq!(run(t0 + DISPLAY_HANDLE_CACHE_TTL), 2);
        assert_eq!(fetches.get(), 2);
        assert_eq!(*fully_dropped.borrow(), vec![1]);
    }

    #[test]
    fn main_display_cache_error_invalidates_and_retries_once() {
        let t0 = Instant::now();
        let cache: Mutex<MainDisplayCache<u32, u32>> =
            Mutex::new(MainDisplayCache::new(DISPLAY_HANDLE_CACHE_TTL));
        let id1 = test_display_identity(1, 0.0, 0.0, 1600.0, 1200.0, 1600, 1200, 1.0);
        let id2 = test_display_identity(2, 0.0, 0.0, 1920.0, 1080.0, 1920, 1080, 1.0);
        let active_id = Cell::new(id1);
        let fetches = Cell::new(0u32);
        let captures = Cell::new(0u32);
        let dropped = std::cell::RefCell::new(Vec::<(u32, Option<u32>)>::new());

        // Warm the cache with display 1 and overlay 101 for id1.
        let seeded = capture_with_display_cache(
            &cache,
            Some(42),
            t0 + Duration::from_secs(5),
            || t0,
            || active_id.get(),
            |_| true,
            |_, overlay_id| {
                let next = fetches.get() + 1;
                fetches.set(next);
                Ok(test_display_handles(
                    next,
                    overlay_id.map(|wid| (wid, 100 + next)),
                ))
            },
            |display, overlay| {
                captures.set(captures.get() + 1);
                Ok((*display, overlay.copied()))
            },
            drop,
        )
        .expect("seed capture succeeds");
        assert_eq!(seeded, (1, Some(101)));

        // Cached handles fail (and live display switches to id2 mid-capture):
        // evict display 1 + overlay 101, re-read id2, fetch display 2 + overlay
        // 102, retry once, cache the fresh pair.
        let retried = capture_with_display_cache(
            &cache,
            Some(42),
            t0 + Duration::from_secs(5),
            || t0 + Duration::from_secs(1),
            || active_id.get(),
            |_| true,
            |requested, overlay_id| {
                assert_eq!(
                    requested, id2,
                    "retry must fetch the refreshed live identity"
                );
                assert_eq!(overlay_id, Some(42));
                assert!(
                    dropped.borrow().contains(&(1, Some(101))),
                    "failed cached display and overlay handles must be released before refetch"
                );
                let next = fetches.get() + 1;
                fetches.set(next);
                Ok(test_display_handles(
                    next,
                    overlay_id.map(|wid| (wid, 100 + next)),
                ))
            },
            |display, overlay| {
                captures.set(captures.get() + 1);
                if *display == 1 {
                    active_id.set(id2);
                    anyhow::bail!("stale display handle");
                }
                Ok((*display, overlay.copied()))
            },
            |handles| {
                assert!(cache.try_lock().is_ok());
                let display_dropped = Arc::strong_count(&handles.display) == 1;
                let overlay_dropped = handles
                    .overlay
                    .as_ref()
                    .filter(|(_, win)| Arc::strong_count(win) == 1)
                    .map(|(_, win)| **win);
                if display_dropped || overlay_dropped.is_some() {
                    dropped
                        .borrow_mut()
                        .push((*handles.display, overlay_dropped));
                }
                drop(handles);
            },
        )
        .expect("retry with fresh handles succeeds");
        assert_eq!(retried, (2, Some(102)));
        assert_eq!(fetches.get(), 2);
        assert_eq!(captures.get(), 3);

        // If both the cached handles and the fresh retry fail, fail without a
        // third attempt and leave the cache empty.
        let both_failed = capture_with_display_cache(
            &cache,
            Some(42),
            t0 + Duration::from_secs(5),
            || t0 + Duration::from_secs(2),
            || active_id.get(),
            |_| true,
            |_, overlay_id| {
                let next = fetches.get() + 1;
                fetches.set(next);
                Ok(test_display_handles(
                    next,
                    overlay_id.map(|wid| (wid, 100 + next)),
                ))
            },
            |display, _| -> anyhow::Result<u32> {
                captures.set(captures.get() + 1);
                anyhow::bail!("capture failed for handle {display}")
            },
            drop,
        )
        .expect_err("double failure returns error")
        .to_string();
        assert!(
            both_failed.contains("capture failed for handle 2"),
            "{both_failed}"
        );
        assert!(
            both_failed.contains("capture failed for handle 3"),
            "{both_failed}"
        );
        assert_eq!(fetches.get(), 3);
        assert_eq!(captures.get(), 5);
        assert!(cache.lock().unwrap().is_empty());

        // A failure on a cold miss (fresh handles) does not retry.
        let cold_err = capture_with_display_cache(
            &cache,
            None,
            t0 + Duration::from_secs(5),
            || t0 + Duration::from_secs(3),
            || active_id.get(),
            |_| true,
            |_, _| {
                let next = fetches.get() + 1;
                fetches.set(next);
                Ok(test_display_handles(next, None))
            },
            |_, _| -> anyhow::Result<u32> {
                captures.set(captures.get() + 1);
                anyhow::bail!("cold capture failed")
            },
            drop,
        )
        .expect_err("cold failure returns error")
        .to_string();
        assert!(cold_err.contains("cold capture failed"), "{cold_err}");
        assert_eq!(fetches.get(), 4);
        assert_eq!(captures.get(), 6);
        assert!(cache.lock().unwrap().is_empty());
    }

    #[test]
    fn main_display_cache_respects_deadline_and_mid_flight_identity_change() {
        let t0 = Instant::now();
        let clock = Cell::new(t0);
        let cache: Mutex<MainDisplayCache<u32, u32>> =
            Mutex::new(MainDisplayCache::new(DISPLAY_HANDLE_CACHE_TTL));
        let id1 = test_display_identity(1, 0.0, 0.0, 1600.0, 1200.0, 1600, 1200, 1.0);
        let id2 = test_display_identity(2, 0.0, 0.0, 1600.0, 1200.0, 1600, 1200, 1.0);
        cache
            .lock()
            .unwrap()
            .insert_at(id1, test_display_handles(1, Some((42, 101))), t0);

        // Cached capture fails after deadline expires: evict, do not refetch.
        let fetches = Cell::new(0u32);
        let deadline = t0 + Duration::from_secs(5);
        let err = capture_with_display_cache(
            &cache,
            Some(42),
            deadline,
            || clock.get(),
            || id1,
            |_| true,
            |_, _| -> anyhow::Result<CachedMainDisplayHandles<u32, u32>> {
                fetches.set(fetches.get() + 1);
                Ok(test_display_handles(2, Some((42, 102))))
            },
            |_, _| -> anyhow::Result<u32> {
                clock.set(deadline);
                anyhow::bail!("capture failed at deadline")
            },
            drop,
        )
        .expect_err("expired deadline blocks retry")
        .to_string();
        assert!(err.contains("capture failed at deadline"), "{err}");
        assert!(err.contains("deadline expired before retry"), "{err}");
        assert_eq!(fetches.get(), 0);
        assert!(cache.lock().unwrap().is_empty());

        // A late-returning fresh capture after deadline does not populate cache.
        let t1 = t0 + Duration::from_secs(10);
        clock.set(t1);
        let late_deadline = t1 + Duration::from_secs(5);
        let late = capture_with_display_cache(
            &cache,
            None,
            late_deadline,
            || clock.get(),
            || id1,
            |_| true,
            |_, _| Ok(test_display_handles(3, None)),
            |display, _| {
                clock.set(late_deadline);
                Ok(*display)
            },
            drop,
        )
        .expect("completed frame is returned");
        assert_eq!(late, 3);
        assert!(cache.lock().unwrap().is_empty());

        // A display change during a fresh capture skips caching the old handle.
        let t2 = t0 + Duration::from_secs(20);
        clock.set(t2);
        let live_id = Cell::new(id1);
        let ok = capture_with_display_cache(
            &cache,
            None,
            t2 + Duration::from_secs(5),
            || clock.get(),
            || live_id.get(),
            |_| true,
            |_, _| Ok(test_display_handles(4, None)),
            |display, _| {
                live_id.set(id2);
                Ok(*display)
            },
            drop,
        )
        .expect("capture completes");
        assert_eq!(ok, 4);
        assert!(cache.lock().unwrap().is_empty());
    }

    #[test]
    fn main_display_cache_clear_and_ptr_eq_eviction() {
        let t0 = Instant::now();
        let mut cache: MainDisplayCache<u32, u32> = MainDisplayCache::new(DISPLAY_HANDLE_CACHE_TTL);
        let id = test_display_identity(1, 0.0, 0.0, 1600.0, 1200.0, 1600, 1200, 1.0);
        let shared_display = Arc::new(1);
        let first = CachedMainDisplayHandles {
            display: Arc::clone(&shared_display),
            overlay: Some((42, Arc::new(10))),
        };
        let replacement = CachedMainDisplayHandles {
            display: Arc::clone(&shared_display),
            overlay: Some((42, Arc::new(20))),
        };

        assert!(cache.insert_at(id, first.clone(), t0).is_none());
        let replaced = cache
            .insert_at(id, replacement.clone(), t0)
            .expect("returns replaced handles");
        assert!(replaced.ptr_eq(&first));

        // Evicting `first` must not drop `replacement` even when display Arc matches.
        assert!(cache.remove_if_ptr_eq(&first).is_none());
        let (hit, evicted) = cache.get_at(&id, Some(42), t0);
        assert!(evicted.is_none());
        assert!(hit.expect("replacement remains").ptr_eq(&replacement));

        // Clear removes and returns the stored handles (e.g. consent refusal).
        let cleared = cache.clear().expect("clear returns stored handles");
        assert!(cleared.ptr_eq(&replacement));
        assert!(cache.is_empty());
    }

    #[test]
    fn capture_caches_clear_on_consent_refusal_wake_failure_and_worker_timeout() {
        let t0 = Instant::now();
        let id = test_display_identity(1, 0.0, 0.0, 1600.0, 1200.0, 1600, 1200, 1.0);
        let display_cache: Mutex<MainDisplayCache<u32, u32>> =
            Mutex::new(MainDisplayCache::new(DISPLAY_HANDLE_CACHE_TTL));
        let plan_cache: Mutex<TimedCache<u32, Arc<u32>>> = Mutex::new(TimedCache::new(
            WINDOW_PLAN_CACHE_TTL,
            WINDOW_PLAN_CACHE_CAPACITY,
        ));
        let display_releases = Cell::new(0u32);
        let plan_releases = Cell::new(0u32);

        let seed = || {
            display_cache.lock().unwrap().insert_at(
                id,
                test_display_handles(1, Some((42, 101))),
                t0,
            );
            plan_cache.lock().unwrap().insert_at(10, Arc::new(10), t0);
            plan_cache.lock().unwrap().insert_at(20, Arc::new(20), t0);
        };
        let clear_both = || {
            clear_main_display_cache(&display_cache, |handles| {
                assert!(
                    display_cache.try_lock().is_ok(),
                    "display handles must drop outside mutex"
                );
                assert_eq!(Arc::strong_count(&handles.display), 1);
                assert_eq!(
                    handles
                        .overlay
                        .as_ref()
                        .map(|(wid, win)| (*wid, Arc::strong_count(win))),
                    Some((42, 1))
                );
                display_releases.set(display_releases.get() + 1);
                drop(handles);
            });
            clear_timed_cache(&plan_cache, |plans| {
                assert!(
                    plan_cache.try_lock().is_ok(),
                    "window plans must drop outside mutex"
                );
                assert_eq!(plans.len(), 2);
                plan_releases.set(plan_releases.get() + 1);
                drop(plans);
            });
        };

        // Consent allowed preserves both caches; consent refusal clears both.
        seed();
        assert!(check_capture_consent_with(|| None, clear_both).is_ok());
        assert!(!display_cache.lock().unwrap().is_empty());
        assert_eq!(plan_cache.lock().unwrap().len(), 2);
        let err = check_capture_consent_with(|| Some("consent denied".into()), clear_both)
            .expect_err("consent refusal fails");
        assert!(err.to_string().contains("consent denied"));
        assert!(display_cache.lock().unwrap().is_empty());
        assert_eq!(plan_cache.lock().unwrap().len(), 0);
        assert_eq!((display_releases.get(), plan_releases.get()), (1, 1));

        // Display wake success preserves both; wake failure clears both.
        seed();
        assert!(wake_for_capture_with(|| Ok::<(), anyhow::Error>(()), clear_both).is_ok());
        assert!(!display_cache.lock().unwrap().is_empty());
        assert_eq!(plan_cache.lock().unwrap().len(), 2);
        let err = wake_for_capture_with(|| Err(anyhow::anyhow!("display asleep")), clear_both)
            .expect_err("wake failure fails");
        assert!(err.to_string().contains("display asleep"));
        assert!(display_cache.lock().unwrap().is_empty());
        assert_eq!(plan_cache.lock().unwrap().len(), 0);
        assert_eq!((display_releases.get(), plan_releases.get()), (2, 2));

        // Worker non-timeout outcomes preserve both; TimedOut clears both.
        seed();
        assert!(finish_bounded_worker_with(Ok(1u8), clear_both).is_ok());
        assert!(finish_bounded_worker_with::<u8, _>(
            Err(NativeWorkerError::Busy("busy".into())),
            clear_both,
        )
        .is_err());
        assert!(finish_bounded_worker_with::<u8, _>(
            Err(NativeWorkerError::Stalled("stalled".into())),
            clear_both,
        )
        .is_err());
        assert!(finish_bounded_worker_with::<u8, _>(
            Err(NativeWorkerError::Failed(anyhow::anyhow!("failed"))),
            clear_both,
        )
        .is_err());
        assert!(!display_cache.lock().unwrap().is_empty());
        assert_eq!(plan_cache.lock().unwrap().len(), 2);
        assert!(matches!(
            finish_bounded_worker_with::<u8, _>(
                Err(NativeWorkerError::TimedOut("timed out".into())),
                clear_both,
            ),
            Err(NativeWorkerError::TimedOut(_))
        ));
        assert!(display_cache.lock().unwrap().is_empty());
        assert_eq!(plan_cache.lock().unwrap().len(), 0);
        assert_eq!((display_releases.get(), plan_releases.get()), (3, 3));
    }
}
