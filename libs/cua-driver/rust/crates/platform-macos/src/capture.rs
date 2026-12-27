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
//! A process-local bounded warm cache (TTL 60 s, capacity 32) reuses
//! `SCContentFilter` + `SCStreamConfiguration` plans across rapid captures of
//! the same window id so warm hits skip `SCShareableContent::get` and plan
//! construction. For plan-cache misses, a separate single-slot process-local
//! filtered `SCShareableContent` snapshot cache (TTL 15 s,
//! `exclude_desktop_windows = true, on_screen_windows_only = true`) is
//! populated lazily on a dedicated single-flight worker when window capture
//! runs; concurrent callers join an in-flight query, and any missing or stale
//! window entry is invalidated and refetched once. Neither
//! cache is a persistent `SCStream` or frame cache.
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

use cua_driver_core::capture_warmup::CaptureWarmup;
use cua_driver_core::image_utils::capped_dimensions;
pub use cua_driver_core::image_utils::{CapturedImage, RgbaFrame};
use cua_driver_core::single_flight::{
    Refusal, SingleFlight, SingleFlightDeadline, SingleFlightFlight, SingleFlightPermit, Unanswered,
};
use objc2::rc::autoreleasepool;
use std::collections::HashMap;
use std::hash::Hash;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, OnceLock};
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
    Stalled,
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
    /// See [`CapturedWindow::native_size`].
    pub(crate) native_size: Option<(u32, u32)>,
    pub backend: Option<CaptureBackend>,
    pub(crate) verified_window: Option<crate::windows::WindowDescription>,
    pub timed_out: bool,
    pub elapsed_ms: u64,
    pub attempts: Vec<CaptureAttempt>,
}

/// Captured window image alongside the post-capture `WindowDescription` when
/// the backend already verified window identity against WindowServer.
#[derive(Debug, Clone)]
struct CapturedWindow {
    image: CapturedImage,
    /// The window's full pixel size when ScreenCaptureKit already scaled
    /// `image` down from it; `None` when `image` is at native size. Coordinate
    /// frames are always derived from the native size.
    native_size: Option<(u32, u32)>,
    verified_window: Option<crate::windows::WindowDescription>,
}

impl CapturedWindow {
    const fn unverified(image: CapturedImage) -> Self {
        Self {
            image,
            native_size: None,
            verified_window: None,
        }
    }
}

/// The native pixel size of a captured window (see
/// [`CapturedWindow::native_size`]).
pub(crate) fn native_dimensions(
    image: &CapturedImage,
    native_size: Option<(u32, u32)>,
) -> anyhow::Result<(u32, u32)> {
    native_size.map_or_else(|| image.dimensions(), Ok)
}

#[derive(Debug)]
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

    cua_driver_core::process::wait_or_kill(&mut child, deadline, SUBPROCESS_POLL_INTERVAL)
        .map_err(|error| SubprocessError::Io(anyhow::Error::from(error)))?
        .ok_or_else(|| SubprocessError::TimedOut {
            elapsed: started.elapsed(),
        })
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
    /// Exact display-mode pixels-per-point ratio, or `None` when
    /// `CGDisplayCopyDisplayMode` returned no usable mode. Cached alongside
    /// `scale_bits` so `computed_window_size` never repeats a mode lookup.
    known_scale: Option<f32>,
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
    /// The window's display-local frame when `filter` is a display filter
    /// cropped to it.
    source_rect: Option<screencapturekit::cg::CGRect>,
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
    let known_scale = known_display_scale(&display);
    DisplayCandidate {
        display_id,
        frame,
        scale_bits: scale_to_bits(known_scale.unwrap_or(1.0)),
        known_scale,
        is_mirrored: display.mirrors_display() != 0,
    }
}

/// Safety TTL for cached active-display geometry when a process does not spin
/// a `CFRunLoop` or cannot register `CGDisplayRegisterReconfigurationCallback`.
const ACTIVE_DISPLAY_CACHE_TTL: Duration = Duration::from_secs(5);
/// Observer-backed TTL when `CGDisplayRegisterReconfigurationCallback` is
/// registered and the main run loop is pumped (matching the Space and
/// screen-lock caches).
const ACTIVE_DISPLAY_CACHE_OBSERVER_TTL: Duration = Duration::from_secs(60);

fn active_display_cache_ttl(callback_registered: bool, main_queue_available: bool) -> Duration {
    if callback_registered && main_queue_available {
        ACTIVE_DISPLAY_CACHE_OBSERVER_TTL
    } else {
        ACTIVE_DISPLAY_CACHE_TTL
    }
}

struct ActiveDisplaySnapshot {
    fetched_at: Instant,
    main_display_id: u32,
    candidates: Vec<DisplayCandidate>,
}

struct ActiveDisplayCache {
    /// Incremented on every invalidation so a concurrent fetch that started
    /// before a display reconfiguration cannot write a stale snapshot back.
    generation: u64,
    entry: Option<ActiveDisplaySnapshot>,
}

impl ActiveDisplayCache {
    const fn new() -> Self {
        Self {
            generation: 0,
            entry: None,
        }
    }

    fn invalidate(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.entry = None;
    }
}

fn active_display_cache() -> &'static Mutex<ActiveDisplayCache> {
    static CACHE: Mutex<ActiveDisplayCache> = Mutex::new(ActiveDisplayCache::new());
    &CACHE
}

fn lock_active_display_cache(
    cache: &Mutex<ActiveDisplayCache>,
) -> std::sync::MutexGuard<'_, ActiveDisplayCache> {
    cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

static DISPLAY_RECONFIG_GENERATION: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Monotonic counter bumped on every `CGDisplayRegisterReconfigurationCallback`.
pub(crate) fn display_reconfig_generation() -> u64 {
    DISPLAY_RECONFIG_GENERATION.load(Ordering::Acquire)
}

fn invalidate_active_display_cache() {
    lock_active_display_cache(active_display_cache()).invalidate();
    invalidate_shareable_content_cache();
    invalidate_window_capture_flights();
    crate::input::skylight::invalidate_space_cache();
    crate::windows::invalidate_window_description_cache();
    invalidate_window_parent_cache();
}

unsafe extern "C" fn display_reconfiguration_callback(
    _display: core_graphics::display::CGDirectDisplayID,
    _flags: u32,
    _user_info: *const libc::c_void,
) {
    DISPLAY_RECONFIG_GENERATION.fetch_add(1, Ordering::AcqRel);
    invalidate_active_display_cache();
    crate::events::note_displays();
}

pub(crate) fn ensure_display_reconfiguration_callback() -> bool {
    if !crate::session::has_graphic_access() {
        return false;
    }
    static REGISTERED: OnceLock<bool> = OnceLock::new();
    *REGISTERED.get_or_init(|| {
        // SAFETY: `display_reconfiguration_callback` is a stateless `extern "C"`
        // function that only clears process-local cache mutexes (releasing any
        // evicted ScreenCaptureKit snapshot outside the lock inside an
        // autorelease pool, without making any CoreGraphics calls) and never
        // dereferences `user_info`.
        let status = unsafe {
            core_graphics::display::CGDisplayRegisterReconfigurationCallback(
                display_reconfiguration_callback,
                std::ptr::null(),
            )
        };
        if status != 0 {
            tracing::debug!(
                status,
                "CGDisplayRegisterReconfigurationCallback failed; relying on TTL-bounded display cache"
            );
            false
        } else {
            true
        }
    })
}

#[cfg(test)]
pub(crate) fn trigger_display_reconfiguration_for_test() {
    // SAFETY: passing null user_info matches our registered callback contract.
    unsafe { display_reconfiguration_callback(1, 0, std::ptr::null()) };
}

fn active_display_snapshot_with<N, F>(
    cache: &Mutex<ActiveDisplayCache>,
    ttl: Duration,
    now: N,
    fetch: F,
) -> Option<(u32, Vec<DisplayCandidate>)>
where
    N: Fn() -> Instant,
    F: FnOnce() -> Option<(u32, Vec<DisplayCandidate>)>,
{
    let generation = {
        let guard = lock_active_display_cache(cache);
        let current = now();
        if let Some(entry) = guard.entry.as_ref() {
            let age = current
                .checked_duration_since(entry.fetched_at)
                .unwrap_or(Duration::ZERO);
            if age < ttl {
                return Some((entry.main_display_id, entry.candidates.clone()));
            }
        }
        guard.generation
    };
    let snapshot = fetch()?;
    let fetched_at = now();
    let mut guard = lock_active_display_cache(cache);
    if guard.generation == generation {
        guard.entry = Some(ActiveDisplaySnapshot {
            fetched_at,
            main_display_id: snapshot.0,
            candidates: snapshot.1.clone(),
        });
    }
    Some(snapshot)
}

fn fetch_active_display_snapshot() -> Option<(u32, Vec<DisplayCandidate>)> {
    use core_graphics::display::CGDisplay;

    let ids = CGDisplay::active_displays().ok()?;
    let candidates = ids
        .into_iter()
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
        .collect();
    Some((current_main_display_id(), candidates))
}

fn active_display_snapshot() -> (u32, Vec<DisplayCandidate>) {
    let callback_registered = ensure_display_reconfiguration_callback();
    let ttl = active_display_cache_ttl(
        callback_registered,
        crate::ax::main_thread::main_queue_available(),
    );
    active_display_snapshot_with(
        active_display_cache(),
        ttl,
        Instant::now,
        fetch_active_display_snapshot,
    )
    .unwrap_or_else(|| (current_main_display_id(), Vec::new()))
}

fn current_window_capture_description_and_identity(
    window_id: u32,
    mode: WindowCaptureMode,
) -> anyhow::Result<(crate::windows::WindowDescription, WindowCaptureIdentity)> {
    let info = crate::windows::describe_window(window_id)
        .ok_or_else(|| anyhow::anyhow!("WindowServer no longer lists window id {window_id}"))?;
    let identity = window_capture_identity(&info, mode);
    Ok((info, identity))
}

fn current_window_capture_identity(
    window_id: u32,
    mode: WindowCaptureMode,
) -> anyhow::Result<WindowCaptureIdentity> {
    current_window_capture_description_and_identity(window_id, mode).map(|(_, identity)| identity)
}

fn resolve_window_capture_identity_with(
    window_id: u32,
    preflight: Option<&crate::windows::WindowDescription>,
    from_description: impl FnOnce(&crate::windows::WindowDescription) -> WindowCaptureIdentity,
    describe_live: impl FnOnce() -> anyhow::Result<WindowCaptureIdentity>,
) -> anyhow::Result<WindowCaptureIdentity> {
    match preflight.filter(|desc| desc.window_id == window_id) {
        Some(desc) => Ok(from_description(desc)),
        None => describe_live(),
    }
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
    let (main_display_id, candidates) = active_display_snapshot();
    let display =
        window_display_binding(mode, info.is_on_screen, frame, &candidates, main_display_id);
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

/// Cached snapshot dimensions for a window whose full live
/// [`WindowCaptureIdentity`] still matches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CachedWindowDimensions {
    pub(crate) size: (u32, u32),
    /// Whether the cached capture plan has produced at least one verified
    /// snapshot frame.
    pub(crate) verified_snapshot: bool,
}

/// A cached snapshot capture plan can supply dimensions only while the entire
/// live identity still matches. Foreground pointer actions reuse it directly
/// with no screen read, AX query, or second window lookup on a warm hit;
/// background callers must also verify `verified_snapshot` along with consent,
/// Screen Recording, parent-window, and panel guards (matching
/// [`computed_window_size`]).
pub(crate) fn cached_window_dimensions(
    info: &crate::windows::WindowDescription,
) -> Option<CachedWindowDimensions> {
    let mode = WindowCaptureMode::Snapshot;
    let plan = lock_window_plan_cache().get_cloned_at(&(info.window_id, mode), Instant::now())?;
    (plan.identity == window_capture_identity(info, mode)).then(|| CachedWindowDimensions {
        size: (plan.config.width(), plan.config.height()),
        verified_snapshot: plan.verified_snapshot.load(Ordering::Relaxed),
    })
}

const WINDOW_PLAN_CACHE_TTL: Duration = Duration::from_secs(60);
const WINDOW_PLAN_CACHE_CAPACITY: usize = 32;
/// Default unified wall-clock deadline covering the entire window screenshot
/// attempt across all backends (ScreenCaptureKit, `screencapture`, SkyLight).
pub const DEFAULT_WINDOW_CAPTURE_TIMEOUT: Duration =
    Duration::from_millis(cua_driver_core::tool_schema::CAPTURE_TIMEOUT_MS_DEFAULT);

/// Permits at most one ScreenCaptureKit window worker. Same-`(window_id,
/// max_dim)` callers coalesce onto an active flight via
/// [`window_capture_coordinator`] instead of starting duplicate work; if an
/// Apple completion callback never fires, the timed-out worker keeps the gate
/// so mismatched callers fail fast without leaking blocked threads.
static WINDOW_CAPTURE_GATE: LazyLock<Arc<SingleFlight>> = LazyLock::new(open_gate);

/// Dedicated single-slot worker for `SLSHWCaptureWindowList`, keeping a blocked
/// WindowServer capture from leaking extra threads or blocking ScreenCaptureKit.
static SKYLIGHT_CAPTURE_GATE: LazyLock<Arc<SingleFlight>> = LazyLock::new(open_gate);

/// A gate that reopens as soon as a timed-out worker returns.
fn open_gate() -> Arc<SingleFlight> {
    Arc::new(SingleFlight::new(Duration::ZERO))
}

/// Typed error returned when an active ScreenCaptureKit window worker skips
/// further work because its shared deadline expired or no waiters remained.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
struct CaptureFlightAborted(String);

fn capture_flight_aborted(message: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(CaptureFlightAborted(message.into()))
}

fn is_synthetic_deadline_or_cancel_abort(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause.downcast_ref::<CaptureFlightAborted>().is_some()
            || matches!(
                cause.downcast_ref::<ShareableContentError>(),
                Some(ShareableContentError::TimedOut(_))
            )
    })
}

#[derive(Debug)]
enum NativeWorkerError {
    Stalled(String),
    Busy(String),
    TimedOut(String),
    Failed(anyhow::Error),
}

impl NativeWorkerError {
    fn from_anyhow(error: anyhow::Error) -> Self {
        if error
            .chain()
            .any(|cause| cause.downcast_ref::<CaptureFlightAborted>().is_some())
        {
            return Self::TimedOut(format!("{error:#}"));
        }
        if let Some(sc_error) = error
            .chain()
            .find_map(|cause| cause.downcast_ref::<ShareableContentError>())
        {
            return match sc_error {
                ShareableContentError::TimedOut(_) => Self::TimedOut(format!("{error:#}")),
                ShareableContentError::Stalled(_) => Self::Stalled(format!("{error:#}")),
                ShareableContentError::Busy(_) => Self::Busy(format!("{error:#}")),
                ShareableContentError::Failed(_) => Self::Failed(error),
            };
        }
        Self::Failed(error)
    }

    fn into_anyhow(self) -> anyhow::Error {
        match self {
            Self::Stalled(msg) | Self::Busy(msg) | Self::TimedOut(msg) => anyhow::anyhow!(msg),
            Self::Failed(error) => error,
        }
    }

    fn outcome(&self) -> CaptureAttemptOutcome {
        match self {
            Self::Stalled(_) => CaptureAttemptOutcome::Stalled,
            Self::Busy(_) => CaptureAttemptOutcome::Busy,
            Self::TimedOut(_) => CaptureAttemptOutcome::Timeout,
            Self::Failed(_) => CaptureAttemptOutcome::Error,
        }
    }
}

fn map_unanswered_worker(backend_label: &str, error: Unanswered) -> NativeWorkerError {
    match error {
        Unanswered::Refused(Refusal::Busy {
            stalled: Some(since),
            ..
        }) => NativeWorkerError::Stalled(format!(
            "a timed-out {backend_label} worker is still blocked after {} ms",
            since.elapsed().as_millis()
        )),
        Unanswered::Refused(_) => {
            NativeWorkerError::Busy(format!("{backend_label} capture already in flight"))
        }
        Unanswered::NotStarted(error) => NativeWorkerError::Failed(anyhow::anyhow!(
            "failed to start {backend_label} worker: {error}"
        )),
        Unanswered::TimedOut => {
            NativeWorkerError::TimedOut(format!("{backend_label} capture timed out"))
        }
        Unanswered::Lost => NativeWorkerError::Failed(anyhow::anyhow!(
            "{backend_label} worker ended without a result"
        )),
    }
}

/// Lock-free monotonic deadline shared with an active ScreenCaptureKit window
/// capture worker. Updated under [`WindowCaptureCoordinatorState`]'s mutex to
/// the furthest deadline among all currently waiting callers so a joined retry
/// prevents the worker from discarding a fresh frame after an earlier caller
/// timed out.
struct WindowCaptureDeadline {
    origin: Instant,
    offset_ns: AtomicU64,
}

impl WindowCaptureDeadline {
    fn new(origin: Instant, deadline: Instant) -> Self {
        Self {
            origin,
            offset_ns: AtomicU64::new(Self::encode(origin, deadline)),
        }
    }

    fn encode(origin: Instant, deadline: Instant) -> u64 {
        deadline
            .saturating_duration_since(origin)
            .as_nanos()
            .min(u128::from(u64::MAX)) as u64
    }

    fn set(&self, deadline: Instant) {
        self.offset_ns
            .store(Self::encode(self.origin, deadline), Ordering::Release);
    }

    fn current(&self) -> Instant {
        self.origin
            .checked_add(Duration::from_nanos(self.offset_ns.load(Ordering::Acquire)))
            .unwrap_or(self.origin)
    }
}

/// Shared liveness and deadline view passed into a coalesced ScreenCaptureKit
/// window capture worker.
struct WindowCaptureFlightControl {
    cancelled: Arc<AtomicBool>,
    waiters: Arc<AtomicUsize>,
    deadline: WindowCaptureDeadline,
    has_active_waiter: Box<dyn Fn(Instant) -> bool + Send + Sync>,
}

impl WindowCaptureFlightControl {
    fn new<R>(
        cancelled: Arc<AtomicBool>,
        origin: Instant,
        deadline: Instant,
        has_active_waiter: R,
    ) -> Self
    where
        R: Fn(Instant) -> bool + Send + Sync + 'static,
    {
        Self {
            cancelled,
            waiters: Arc::new(AtomicUsize::new(1)),
            deadline: WindowCaptureDeadline::new(origin, deadline),
            has_active_waiter: Box::new(has_active_waiter),
        }
    }

    fn cancelled(&self) -> &AtomicBool {
        &self.cancelled
    }

    fn deadline(&self) -> &WindowCaptureDeadline {
        &self.deadline
    }

    fn should_skip(&self, now: Instant) -> bool {
        // Defer `self.deadline.current()` behind a closure so `waiters`
        // (Acquire) is loaded before reading `deadline`.
        let fast_skip = should_skip_sck_capture_with_waiters(
            &self.cancelled,
            &self.waiters,
            || self.deadline.current(),
            now,
        );
        if !fast_skip {
            return false;
        }
        // Slow path: re-check coordinator state under its mutex (never acquiring
        // `gate`; no caller holds a mutex here) so a newly attached retry with
        // remaining budget is not aborted by an earlier caller's expiry.
        !(self.has_active_waiter)(now)
    }
}

fn has_active_waiter_and_refresh<T>(
    weak_state: &std::sync::Weak<Mutex<WindowCaptureCoordinatorState<T>>>,
    flight_id: u64,
    now: Instant,
) -> bool {
    let Some(state_arc) = weak_state.upgrade() else {
        return false;
    };
    let state = lock_window_capture_state(&state_arc);
    let Some(flight) = state.flights.iter().find(|flight| flight.id == flight_id) else {
        return false;
    };
    let Some(max_deadline) = flight
        .waiters
        .iter()
        .map(|entry| entry.deadline)
        .filter(|limit| remaining_budget_at(*limit, now).is_some())
        .max()
    else {
        return false;
    };
    // Publish deadline and cleared cancellation before exposing the active
    // waiter count so concurrent Acquire reads observe both.
    flight.control.deadline.set(max_deadline);
    flight.control.cancelled.store(false, Ordering::Release);
    flight
        .control
        .waiters
        .store(flight.waiters.len(), Ordering::Release);
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WindowCaptureFlightKey {
    window_id: u32,
    max_dim: u32,
}

/// Zero-IPC bit-exact subset of [`crate::windows::WindowDescription`] used to
/// avoid coalescing callers that observed different window ownership, layer,
/// visibility, or geometry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PreflightWindowIdentity {
    pid: i32,
    layer: i32,
    is_on_screen: bool,
    x: u64,
    y: u64,
    width: u64,
    height: u64,
}

impl PreflightWindowIdentity {
    fn from_description(
        window_id: u32,
        preflight: Option<&crate::windows::WindowDescription>,
    ) -> Option<Self> {
        let desc = preflight.filter(|desc| desc.window_id == window_id)?;
        Some(Self {
            pid: desc.pid,
            layer: desc.layer,
            is_on_screen: desc.is_on_screen,
            x: f64_bits(desc.bounds.x),
            y: f64_bits(desc.bounds.y),
            width: f64_bits(desc.bounds.width),
            height: f64_bits(desc.bounds.height),
        })
    }

    fn matches(a: Option<Self>, b: Option<Self>) -> bool {
        a == b
    }
}

#[derive(Debug, Clone)]
struct SharedBackendError {
    outcome: CaptureAttemptOutcome,
    message: String,
    /// Set when the worker exited on a synthetic deadline/cancellation abort
    /// while this waiter still had remaining budget, so the waiter may start
    /// one fresh capture instead of inheriting an earlier caller's expiry.
    retry_after_abort: bool,
}

impl SharedBackendError {
    fn from_sck_error(window_id: u32, error: NativeWorkerError) -> Self {
        let attempt = map_sck_worker_error(window_id, error);
        Self {
            outcome: attempt.outcome,
            message: format!("{:#}", attempt.error),
            retry_after_abort: false,
        }
    }

    fn into_attempt_error(self) -> BackendAttemptError {
        BackendAttemptError {
            outcome: self.outcome,
            error: anyhow::anyhow!(self.message),
        }
    }
}

type WindowCaptureNotify<T> = Box<dyn FnOnce(Result<Arc<T>, SharedBackendError>) + Send>;

struct WindowCaptureWaiterEntry<T> {
    id: u64,
    deadline: Instant,
    notify: WindowCaptureNotify<T>,
}

struct InFlightWindowCapture<T> {
    id: u64,
    key: WindowCaptureFlightKey,
    preflight: Option<PreflightWindowIdentity>,
    generation: u64,
    gate_deadline: SingleFlightDeadline,
    gate_expired: bool,
    control: Arc<WindowCaptureFlightControl>,
    waiters: Vec<WindowCaptureWaiterEntry<T>>,
}

struct WindowCaptureCoordinatorState<T> {
    /// Incremented on window-plan eviction/invalidation, window lifecycle
    /// invalidation, and display reconfiguration so new callers never join a
    /// pre-invalidation flight.
    generation: u64,
    next_flight_id: u64,
    next_waiter_id: u64,
    /// Flight currently eligible for coalescing (`None` when idle or right
    /// after invalidation while an older flight is still finishing).
    current_flight_id: Option<u64>,
    /// Active flights (at most 1 in steady state; more than 1 only in the
    /// brief window after a finishing worker drops its `SingleFlightPermit`
    /// and before it acquires this mutex to notify its waiters).
    flights: Vec<InFlightWindowCapture<T>>,
}

impl<T> WindowCaptureCoordinatorState<T> {
    const fn new() -> Self {
        Self {
            generation: 0,
            next_flight_id: 0,
            next_waiter_id: 0,
            current_flight_id: None,
            flights: Vec::new(),
        }
    }

    fn alloc_flight_id(&mut self) -> u64 {
        let id = self.next_flight_id;
        self.next_flight_id = self.next_flight_id.wrapping_add(1);
        id
    }

    fn alloc_waiter_id(&mut self) -> u64 {
        let id = self.next_waiter_id;
        self.next_waiter_id = self.next_waiter_id.wrapping_add(1);
        id
    }
}

fn lock_window_capture_state<T>(
    state: &Mutex<WindowCaptureCoordinatorState<T>>,
) -> std::sync::MutexGuard<'_, WindowCaptureCoordinatorState<T>> {
    state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

struct WindowCaptureFinishGuard<T: Send + Sync + 'static> {
    state: Arc<Mutex<WindowCaptureCoordinatorState<T>>>,
    flight_id: u64,
    window_id: u32,
    permit: Option<SingleFlightPermit>,
    outcome: Option<Result<Arc<T>, SharedBackendError>>,
    synthetic_abort: bool,
}

fn deliver_window_capture_outcome<T>(
    waiter: WindowCaptureWaiterEntry<T>,
    mut outcome: Result<Arc<T>, SharedBackendError>,
    synthetic_abort: bool,
    now: Instant,
) {
    if synthetic_abort && remaining_budget_at(waiter.deadline, now).is_some() {
        if let Err(ref mut err) = outcome {
            err.retry_after_abort = true;
        }
    }
    (waiter.notify)(outcome);
}

impl<T: Send + Sync + 'static> Drop for WindowCaptureFinishGuard<T> {
    fn drop(&mut self) {
        // Release the SingleFlight permit before locking `state` so the lock
        // order is strictly `state -> gate` everywhere, and any waiter woken
        // below sees the gate already reopened.
        drop(self.permit.take());

        let (removed_flight, mut waiters) = {
            let mut state = lock_window_capture_state(&self.state);
            if state.current_flight_id == Some(self.flight_id) {
                state.current_flight_id = None;
            }
            let removed = state
                .flights
                .iter()
                .position(|flight| flight.id == self.flight_id)
                .map(|index| state.flights.swap_remove(index));
            if let Some(mut flight) = removed {
                flight.control.waiters.store(0, Ordering::Release);
                let waiters = std::mem::take(&mut flight.waiters);
                (Some(flight), waiters)
            } else {
                (None, Vec::new())
            }
        };
        drop(removed_flight);

        let (outcome, synthetic_abort) = match self.outcome.take() {
            Some(outcome) => (outcome, self.synthetic_abort),
            None => (
                Err(SharedBackendError::from_sck_error(
                    self.window_id,
                    map_unanswered_worker("ScreenCaptureKit", Unanswered::Lost),
                )),
                false,
            ),
        };
        let finish_now = Instant::now();
        // Notify outside the lock and move `outcome` to the final waiter so a
        // sole waiter receives `Arc::strong_count == 1` with zero buffer clone.
        if let Some(last) = waiters.pop() {
            for waiter in waiters {
                deliver_window_capture_outcome(
                    waiter,
                    outcome.clone(),
                    synthetic_abort,
                    finish_now,
                );
            }
            deliver_window_capture_outcome(last, outcome, synthetic_abort, finish_now);
        }
    }
}

/// Caller subscription to a coalesced ScreenCaptureKit window capture flight.
///
/// Dropping or expiring a subscription removes only this caller's waiter and
/// expires the underlying [`SingleFlight`] gate only when no waiters remain.
struct WindowCaptureWaiter<T> {
    state: Arc<Mutex<WindowCaptureCoordinatorState<T>>>,
    flight_id: u64,
    waiter_id: u64,
    active: bool,
}

impl<T> WindowCaptureWaiter<T> {
    fn complete(&mut self) {
        self.active = false;
    }

    fn expire(mut self) {
        self.detach();
    }

    fn detach(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        let removed_notify = {
            let mut state = lock_window_capture_state(&self.state);
            let Some(flight) = state
                .flights
                .iter_mut()
                .find(|flight| flight.id == self.flight_id)
            else {
                return;
            };
            let Some(index) = flight
                .waiters
                .iter()
                .position(|entry| entry.id == self.waiter_id)
            else {
                return;
            };
            let removed = flight.waiters.swap_remove(index);
            if let Some(max_deadline) = flight.waiters.iter().map(|entry| entry.deadline).max() {
                flight.control.deadline.set(max_deadline);
                flight
                    .control
                    .waiters
                    .store(flight.waiters.len(), Ordering::Release);
            } else {
                flight.control.waiters.store(0, Ordering::Release);
                if flight.gate_expired {
                    flight.control.cancelled.store(true, Ordering::Release);
                } else {
                    flight.gate_expired = true;
                    // Lock order: `state -> gate`.
                    flight.gate_deadline.expire();
                }
            }
            removed.notify
        };
        drop(removed_notify);
    }
}

impl<T> Drop for WindowCaptureWaiter<T> {
    fn drop(&mut self) {
        self.detach();
    }
}

/// Zero-TTL single-flight coalescer paired with a [`SingleFlight`] gate for
/// ScreenCaptureKit window captures.
///
/// Callers requesting the same `(window_id, max_dim)` with compatible preflight
/// identity and matching generation attach to an already-running (including
/// previously timed-out) worker and wait strictly up to their own deadline.
/// Nothing is retained after completion.
struct WindowCaptureCoordinator<T: Send + Sync + 'static> {
    gate: Arc<SingleFlight>,
    state: Arc<Mutex<WindowCaptureCoordinatorState<T>>>,
}

impl<T: Send + Sync + 'static> WindowCaptureCoordinator<T> {
    fn new(gate: Arc<SingleFlight>) -> Self {
        Self {
            gate,
            state: Arc::new(Mutex::new(WindowCaptureCoordinatorState::new())),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn start_or_join_with<N, F>(
        &self,
        thread_name: &str,
        key: WindowCaptureFlightKey,
        preflight: Option<PreflightWindowIdentity>,
        deadline: Instant,
        now: Instant,
        notify: N,
        work: F,
    ) -> Result<WindowCaptureWaiter<T>, BackendAttemptError>
    where
        N: FnOnce(Result<Arc<T>, SharedBackendError>) + Send + 'static,
        F: FnOnce(&WindowCaptureFlightControl) -> anyhow::Result<T> + Send + 'static,
    {
        if remaining_budget_at(deadline, now).is_none() {
            return Err(map_sck_worker_error(
                key.window_id,
                NativeWorkerError::TimedOut("ScreenCaptureKit capture timed out after 0 ms".into()),
            ));
        }

        let mut state = lock_window_capture_state(&self.state);
        let current_gen = state.generation;
        if let Some(current_id) = state.current_flight_id {
            if let Some(index) = state.flights.iter().position(|flight| {
                flight.id == current_id
                    && flight.generation == current_gen
                    && flight.key == key
                    && PreflightWindowIdentity::matches(flight.preflight, preflight)
            }) {
                let waiter_id = state.alloc_waiter_id();
                let flight = &mut state.flights[index];
                flight.waiters.push(WindowCaptureWaiterEntry {
                    id: waiter_id,
                    deadline,
                    notify: Box::new(notify),
                });
                let max_deadline = flight
                    .waiters
                    .iter()
                    .map(|entry| entry.deadline)
                    .fold(deadline, Instant::max);
                // Store deadline and cleared cancellation before exposing the
                // incremented waiter count so an acquiring worker observes both.
                flight.control.deadline.set(max_deadline);
                flight.control.cancelled.store(false, Ordering::Release);
                flight
                    .control
                    .waiters
                    .store(flight.waiters.len(), Ordering::Release);
                return Ok(WindowCaptureWaiter {
                    state: Arc::clone(&self.state),
                    flight_id: current_id,
                    waiter_id,
                    active: true,
                });
            }
        }

        let cancelled = Arc::new(AtomicBool::new(false));
        // Lock order: `state -> gate`.
        let permit = self
            .gate
            .try_acquire_for_with_flag(u64::from(key.window_id), Arc::clone(&cancelled))
            .map_err(|refusal| {
                map_sck_worker_error(
                    key.window_id,
                    map_unanswered_worker("ScreenCaptureKit", Unanswered::Refused(refusal)),
                )
            })?;
        let flight_id = state.alloc_flight_id();
        let waiter_id = state.alloc_waiter_id();
        let gate_deadline = permit.deadline();
        let control_state = Arc::downgrade(&self.state);
        let control = Arc::new(WindowCaptureFlightControl::new(
            cancelled,
            now,
            deadline,
            move |at| has_active_waiter_and_refresh(&control_state, flight_id, at),
        ));
        let guard_state = Arc::clone(&self.state);
        let worker_control = Arc::clone(&control);
        let window_id = key.window_id;
        // Spawn while holding `state` so the worker cannot finish and look up
        // `flight_id` before we publish the flight entry below. If spawning
        // fails, the closure (and `permit`) drops without stalling the gate.
        std::thread::Builder::new()
            .name(thread_name.into())
            .spawn(move || {
                let mut finish = WindowCaptureFinishGuard {
                    state: guard_state,
                    flight_id,
                    window_id,
                    permit: Some(permit),
                    outcome: None,
                    synthetic_abort: false,
                };
                let (outcome, synthetic_abort) =
                    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        work(&worker_control)
                    })) {
                        Ok(Ok(value)) => (Ok(Arc::new(value)), false),
                        Ok(Err(err)) => {
                            let synthetic = is_synthetic_deadline_or_cancel_abort(&err);
                            (
                                Err(SharedBackendError::from_sck_error(
                                    window_id,
                                    NativeWorkerError::from_anyhow(err),
                                )),
                                synthetic,
                            )
                        }
                        Err(_) => (
                            Err(SharedBackendError::from_sck_error(
                                window_id,
                                map_unanswered_worker("ScreenCaptureKit", Unanswered::Lost),
                            )),
                            false,
                        ),
                    };
                finish.synthetic_abort = synthetic_abort;
                finish.outcome = Some(outcome);
            })
            .map_err(|err| {
                map_sck_worker_error(
                    window_id,
                    map_unanswered_worker("ScreenCaptureKit", Unanswered::NotStarted(err)),
                )
            })?;

        state.flights.push(InFlightWindowCapture {
            id: flight_id,
            key,
            preflight,
            generation: current_gen,
            gate_deadline,
            gate_expired: false,
            control,
            waiters: vec![WindowCaptureWaiterEntry {
                id: waiter_id,
                deadline,
                notify: Box::new(notify),
            }],
        });
        state.current_flight_id = Some(flight_id);
        Ok(WindowCaptureWaiter {
            state: Arc::clone(&self.state),
            flight_id,
            waiter_id,
            active: true,
        })
    }

    /// Prevent new callers from joining any flight started before this call.
    /// Existing waiters on an in-flight worker remain tracked and are still
    /// notified on completion or removed cleanly on timeout/drop.
    fn invalidate(&self) {
        let mut state = lock_window_capture_state(&self.state);
        state.generation = state.generation.wrapping_add(1);
        state.current_flight_id = None;
    }

    /// Prevent new callers from joining the current flight if it targets
    /// `window_id`, leaving flights for unrelated windows joinable.
    fn invalidate_for(&self, window_id: u32) {
        let mut state = lock_window_capture_state(&self.state);
        let matches_current = state.current_flight_id.is_some_and(|current_id| {
            state
                .flights
                .iter()
                .any(|flight| flight.id == current_id && flight.key.window_id == window_id)
        });
        if matches_current {
            state.generation = state.generation.wrapping_add(1);
            state.current_flight_id = None;
        }
    }

    #[cfg(test)]
    fn generation(&self) -> u64 {
        lock_window_capture_state(&self.state).generation
    }

    #[cfg(test)]
    fn in_flight_count(&self) -> usize {
        lock_window_capture_state(&self.state).flights.len()
    }

    #[cfg(test)]
    fn total_waiter_count(&self) -> usize {
        lock_window_capture_state(&self.state)
            .flights
            .iter()
            .map(|flight| flight.waiters.len())
            .sum()
    }
}

impl WindowCaptureCoordinator<CapturedWindow> {
    fn start_or_join_sck<N>(
        &self,
        window_id: u32,
        preflight: Option<crate::windows::WindowDescription>,
        max_dim: u32,
        deadline: Instant,
        notify: N,
    ) -> Result<WindowCaptureWaiter<CapturedWindow>, BackendAttemptError>
    where
        N: FnOnce(Result<Arc<CapturedWindow>, SharedBackendError>) + Send + 'static,
    {
        let key = WindowCaptureFlightKey { window_id, max_dim };
        let identity = PreflightWindowIdentity::from_description(window_id, preflight.as_ref());
        self.start_or_join_with(
            "cua-sck-window-capture",
            key,
            identity,
            deadline,
            Instant::now(),
            notify,
            move |control| {
                autoreleasepool(|_| {
                    screenshot_window_bytes_sck_inner(window_id, preflight, max_dim, control)
                })
            },
        )
    }
}

fn window_capture_coordinator() -> &'static WindowCaptureCoordinator<CapturedWindow> {
    static COORDINATOR: LazyLock<WindowCaptureCoordinator<CapturedWindow>> =
        LazyLock::new(|| WindowCaptureCoordinator::new(Arc::clone(&WINDOW_CAPTURE_GATE)));
    &COORDINATOR
}

fn invalidate_window_capture_flights() {
    window_capture_coordinator().invalidate();
}

fn invalidate_window_capture_flights_for(window_id: u32) {
    window_capture_coordinator().invalidate_for(window_id);
}

enum SckFlight {
    Coalesced(WindowCaptureWaiter<CapturedWindow>),
    #[cfg(test)]
    Gate(SingleFlightFlight),
}

impl SckFlight {
    fn complete(&mut self) {
        match self {
            Self::Coalesced(waiter) => waiter.complete(),
            #[cfg(test)]
            Self::Gate(flight) => flight.complete(),
        }
    }

    fn expire(self) {
        match self {
            Self::Coalesced(waiter) => waiter.expire(),
            #[cfg(test)]
            Self::Gate(flight) => flight.expire(),
        }
    }
}

fn run_bounded_worker_with_cancel<T, F>(
    gate: &Arc<SingleFlight>,
    thread_name: &str,
    backend_label: &str,
    timeout: Duration,
    work: F,
) -> Result<T, NativeWorkerError>
where
    T: Send + 'static,
    F: FnOnce(Arc<AtomicBool>) -> anyhow::Result<T> + Send + 'static,
{
    let timed_out = || {
        NativeWorkerError::TimedOut(format!(
            "{backend_label} capture timed out after {} ms",
            timeout.as_millis()
        ))
    };
    if timeout.is_zero() {
        return Err(timed_out());
    }
    match gate.run(thread_name, timeout, |cancelled| {
        autoreleasepool(|_| work(cancelled))
    }) {
        Ok(result) => result.map_err(NativeWorkerError::from_anyhow),
        Err(Unanswered::TimedOut) => Err(timed_out()),
        Err(other) => Err(map_unanswered_worker(backend_label, other)),
    }
}

fn run_bounded_worker<T, F>(
    gate: &Arc<SingleFlight>,
    thread_name: &str,
    backend_label: &str,
    timeout: Duration,
    work: F,
) -> Result<T, NativeWorkerError>
where
    T: Send + 'static,
    F: FnOnce() -> anyhow::Result<T> + Send + 'static,
{
    run_bounded_worker_with_cancel(gate, thread_name, backend_label, timeout, move |_| work())
}

#[cfg(test)]
fn run_native_capture_worker<T, F>(
    gate: &Arc<SingleFlight>,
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
    invalidate_window_capture_flights();
}

fn invalidate_capture_caches() {
    invalidate_main_display_cache();
    invalidate_window_plan_cache();
    invalidate_active_display_cache();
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShareableContentQuery {
    /// Visible normal-or-higher layer window wholly inside one display when
    /// display cropping is allowed, which the plan captures through a display
    /// filter cropped to its frame: skip off-screen and desktop windows.
    VisibleNonDesktop,
    /// Every window the plan captures through a desktop-independent window
    /// filter (off-screen, desktop-layer, live stream, hanging past a display
    /// edge, spanning displays, or with display cropping disabled), and the
    /// fallback after a filtered miss.
    All,
}

impl ShareableContentQuery {
    /// An `SCWindow` taken from an `on_screen_windows_only` enumeration gives
    /// a desktop-independent filter whose content rect covers only the part of
    /// the window that is on a display. A window that hangs past a display edge
    /// was then captured as a crop of its visible part (a 700x892 pt window 31 pt
    /// from the top of a 768 pt display came back 700x737), which no 1x/2x
    /// scale maps onto its bounds, so every pixel action on it was refused.
    /// Only the display-cropped plan, whose source rect is the window frame
    /// itself, may use the filtered enumeration.
    const fn for_identity(identity: WindowCaptureIdentity, allow_display_crop: bool) -> Self {
        if allow_display_crop
            && identity.is_on_screen
            && identity.layer >= 0
            && identity.display_id.is_some()
        {
            Self::VisibleNonDesktop
        } else {
            Self::All
        }
    }
}

/// Monotonic TTL for the process-local filtered `SCShareableContent` snapshot
/// (`exclude_desktop_windows = true, on_screen_windows_only = true`).
pub(crate) const SHAREABLE_CONTENT_CACHE_TTL: Duration = Duration::from_secs(15);

/// Upper bound on each condvar wait slice while waiting on an in-flight
/// `SCShareableContent` fetch so a cancelled or superseded capture worker exits
/// promptly and releases `WINDOW_CAPTURE_GATE`.
const SHAREABLE_CONTENT_WAIT_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Dedicated single-slot worker gate for `SCShareableContent` enumeration so a
/// slow query never blocks `WINDOW_CAPTURE_GATE` and cannot launch duplicate
/// `replayd` RPCs.
static SHAREABLE_CONTENT_GATE: LazyLock<Arc<SingleFlight>> = LazyLock::new(open_gate);

/// Typed error returned by [`ShareableContentCache`] so deadline expiry,
/// stalled workers, and busy gates preserve their [`NativeWorkerError`] and
/// [`CaptureAttemptOutcome`] classification across `anyhow` boundaries.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
enum ShareableContentError {
    #[error("{0}")]
    TimedOut(String),
    #[error("{0}")]
    Stalled(String),
    #[error("{0}")]
    Busy(String),
    #[error("{0}")]
    Failed(String),
}

/// Retained wrapper around an immutable `SCShareableContent` handle whose
/// `Drop` always releases inside an Objective-C autorelease pool regardless of
/// which thread drops the final `Arc`.
struct ShareableContentRef(Option<screencapturekit::prelude::SCShareableContent>);

impl ShareableContentRef {
    fn new(content: screencapturekit::prelude::SCShareableContent) -> Self {
        Self(Some(content))
    }

    fn as_ref(&self) -> &screencapturekit::prelude::SCShareableContent {
        self.0
            .as_ref()
            .expect("SCShareableContent handle is present until Drop")
    }
}

impl Drop for ShareableContentRef {
    fn drop(&mut self) {
        if let Some(content) = self.0.take() {
            autoreleasepool(|_| drop(content));
        }
    }
}

struct CachedShareableContent<T> {
    content: Arc<T>,
    fetched_at: Instant,
}

enum ShareableContentFlightOutcome<T> {
    Ready(Arc<T>),
    Failed(String),
}

impl<T> Clone for ShareableContentFlightOutcome<T> {
    fn clone(&self) -> Self {
        match self {
            Self::Ready(content) => Self::Ready(Arc::clone(content)),
            Self::Failed(err) => Self::Failed(err.clone()),
        }
    }
}

enum ShareableContentWait<T> {
    Done(ShareableContentFlightOutcome<T>),
    TimedOut,
    Cancelled,
}

struct ShareableContentFlight<T> {
    generation: u64,
    started_at: Instant,
    deadline: SingleFlightDeadline,
    outcome: Mutex<Option<ShareableContentFlightOutcome<T>>>,
    done: Condvar,
}

impl<T> ShareableContentFlight<T> {
    fn new(generation: u64, started_at: Instant, deadline: SingleFlightDeadline) -> Self {
        Self {
            generation,
            started_at,
            deadline,
            outcome: Mutex::new(None),
            done: Condvar::new(),
        }
    }
}

struct ShareableContentState<T> {
    /// Incremented on every explicit invalidation so an in-flight fetch started
    /// earlier cannot write a stale snapshot back or be adopted by a caller
    /// requesting a snapshot after invalidation.
    generation: u64,
    entry: Option<CachedShareableContent<T>>,
    in_flight: Option<Arc<ShareableContentFlight<T>>>,
}

impl<T> ShareableContentState<T> {
    const fn new() -> Self {
        Self {
            generation: 0,
            entry: None,
            in_flight: None,
        }
    }
}

fn lock_shareable_content_state<T>(
    state: &Mutex<ShareableContentState<T>>,
) -> std::sync::MutexGuard<'_, ShareableContentState<T>> {
    state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

struct FlightFinishGuard<T: Send + Sync + 'static> {
    state: Arc<Mutex<ShareableContentState<T>>>,
    flight: Arc<ShareableContentFlight<T>>,
    permit: Option<SingleFlightPermit>,
    ttl: Duration,
    started_at: Instant,
    outcome: Option<(ShareableContentFlightOutcome<T>, Instant)>,
}

impl<T: Send + Sync + 'static> Drop for FlightFinishGuard<T> {
    fn drop(&mut self) {
        // Release the SingleFlight permit before clearing `in_flight` and waking
        // waiters so a caller woken after an invalidation can immediately
        // acquire the gate on its next loop iteration.
        drop(self.permit.take());

        let (outcome, completed_at) = self.outcome.take().unwrap_or_else(|| {
            (
                ShareableContentFlightOutcome::Failed(
                    "SCShareableContent worker ended without a result".into(),
                ),
                self.started_at,
            )
        });
        let evicted = {
            let mut state = lock_shareable_content_state(&self.state);
            let mut evicted = None;
            if let ShareableContentFlightOutcome::Ready(ref content) = outcome {
                let elapsed = completed_at
                    .checked_duration_since(self.started_at)
                    .unwrap_or(Duration::ZERO);
                if state.generation == self.flight.generation && elapsed < self.ttl {
                    evicted = state
                        .entry
                        .replace(CachedShareableContent {
                            content: Arc::clone(content),
                            fetched_at: self.started_at,
                        })
                        .map(|old| old.content);
                }
            }
            if state
                .in_flight
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, &self.flight))
            {
                state.in_flight = None;
            }
            // Strict lock order: `state` -> `flight.outcome` (never reversed).
            let mut slot = self
                .flight
                .outcome
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *slot = Some(outcome);
            drop(slot);
            self.flight.done.notify_all();
            evicted
        };
        drop(evicted);
    }
}

struct ShareableContentLookup<T> {
    content: Arc<T>,
    /// True when served from the cache or from an already-running flight
    /// started before this lookup. Callers invalidate and refetch once when the
    /// target window is missing or its identity does not match live state.
    reused: bool,
}

/// Lazy single-slot TTL cache with single-flight coalescing. Populated only on
/// actual window capture; evicted values are always dropped outside the mutex.
struct ShareableContentCache<T: Send + Sync + 'static> {
    gate: Arc<SingleFlight>,
    ttl: Duration,
    state: Arc<Mutex<ShareableContentState<T>>>,
}

impl<T: Send + Sync + 'static> ShareableContentCache<T> {
    fn new(gate: Arc<SingleFlight>, ttl: Duration) -> Self {
        Self {
            gate,
            ttl,
            state: Arc::new(Mutex::new(ShareableContentState::new())),
        }
    }

    fn spawn_flight<N, F>(
        &self,
        thread_name: &str,
        generation: u64,
        started_at: Instant,
        permit: SingleFlightPermit,
        now: N,
        fetch: F,
    ) -> Result<Arc<ShareableContentFlight<T>>, String>
    where
        N: Fn() -> Instant + Send + 'static,
        F: FnOnce() -> ShareableContentFlightOutcome<T> + Send + 'static,
    {
        let flight = Arc::new(ShareableContentFlight::new(
            generation,
            started_at,
            permit.deadline(),
        ));
        let guard_state = Arc::clone(&self.state);
        let guard_flight = Arc::clone(&flight);
        let ttl = self.ttl;
        std::thread::Builder::new()
            .name(thread_name.into())
            .spawn(move || {
                let mut finish = FlightFinishGuard {
                    state: guard_state,
                    flight: guard_flight,
                    permit: Some(permit),
                    ttl,
                    started_at,
                    outcome: None,
                };
                let outcome = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(fetch)) {
                    Ok(outcome) => outcome,
                    Err(_) => ShareableContentFlightOutcome::Failed(
                        "SCShareableContent worker panicked".into(),
                    ),
                };
                finish.outcome = Some((outcome, now()));
            })
            .map_err(|err| format!("failed to start SCShareableContent worker: {err}"))?;
        Ok(flight)
    }

    /// Mark an in-flight worker stalled on `self.gate` and detach it from
    /// `state.in_flight` so subsequent callers fail fast instead of waiting
    /// out another capture deadline behind a wedged RPC.
    fn expire_flight(&self, flight: &Arc<ShareableContentFlight<T>>) {
        let detached = {
            let mut state = lock_shareable_content_state(&self.state);
            let still_pending = flight
                .outcome
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .is_none();
            if still_pending {
                flight.deadline.expire();
            }
            if state
                .in_flight
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, flight))
            {
                state.in_flight.take()
            } else {
                None
            }
        };
        drop(detached);
    }

    fn get_or_fetch_with<D, N, W, F>(
        &self,
        thread_name: &str,
        mut deadline: D,
        cancelled: &AtomicBool,
        now: N,
        mut wait_for_flight: W,
        fetch: F,
    ) -> Result<ShareableContentLookup<T>, ShareableContentError>
    where
        D: FnMut() -> Option<Instant>,
        N: Fn() -> Instant + Clone + Send + 'static,
        W: FnMut(&ShareableContentFlight<T>, &mut D, &AtomicBool) -> ShareableContentWait<T>,
        F: FnOnce() -> Result<Arc<T>, String> + Send + 'static,
    {
        enum Action<T> {
            Hit(Arc<T>),
            Wait {
                flight: Arc<ShareableContentFlight<T>>,
                reused: bool,
            },
            Err(ShareableContentError),
        }

        let mut evicted = None;
        let mut detached = None;
        let action = {
            let mut state = lock_shareable_content_state(&self.state);
            let current = now();
            let mut hit = None;
            if let Some(entry) = state.entry.as_ref() {
                let age = current
                    .checked_duration_since(entry.fetched_at)
                    .unwrap_or(Duration::ZERO);
                if age < self.ttl {
                    hit = Some(Arc::clone(&entry.content));
                } else {
                    evicted = state.entry.take().map(|old| old.content);
                }
            }
            if state.in_flight.as_ref().is_some_and(|flight| {
                flight.generation != state.generation
                    || current
                        .checked_duration_since(flight.started_at)
                        .unwrap_or(Duration::ZERO)
                        >= self.ttl
            }) {
                detached = state.in_flight.take();
            }

            if let Some(content) = hit {
                Action::Hit(content)
            } else if cancelled.load(Ordering::Acquire) {
                Action::Err(ShareableContentError::TimedOut(
                    "SCShareableContent::get timed out: capture superseded".into(),
                ))
            } else if deadline().is_some_and(|d| remaining_budget_at(d, current).is_none()) {
                Action::Err(ShareableContentError::TimedOut(
                    "SCShareableContent::get timed out: capture deadline expired".into(),
                ))
            } else if let Some(flight) = state.in_flight.as_ref() {
                Action::Wait {
                    flight: Arc::clone(flight),
                    reused: true,
                }
            } else {
                match self.gate.try_acquire_for(0) {
                    Ok(permit) => match self.spawn_flight(
                        thread_name,
                        state.generation,
                        current,
                        permit,
                        now.clone(),
                        move || match fetch() {
                            Ok(content) => ShareableContentFlightOutcome::Ready(content),
                            Err(err) => ShareableContentFlightOutcome::Failed(err),
                        },
                    ) {
                        Ok(flight) => {
                            state.in_flight = Some(Arc::clone(&flight));
                            Action::Wait {
                                flight,
                                reused: false,
                            }
                        }
                        Err(err) => Action::Err(ShareableContentError::Failed(err)),
                    },
                    Err(Refusal::Busy {
                        stalled: Some(since),
                        ..
                    }) => Action::Err(ShareableContentError::Stalled(format!(
                        "a timed-out SCShareableContent worker is still blocked after {} ms",
                        since.elapsed().as_millis()
                    ))),
                    Err(Refusal::Busy { stalled: None, .. }) => {
                        Action::Err(ShareableContentError::Busy(
                            "SCShareableContent fetch already in flight".into(),
                        ))
                    }
                    Err(Refusal::Cooling) => Action::Err(ShareableContentError::Busy(
                        "SCShareableContent gate is cooling down".into(),
                    )),
                }
            }
        };
        drop(evicted);
        drop(detached);

        match action {
            Action::Hit(content) => Ok(ShareableContentLookup {
                content,
                reused: true,
            }),
            Action::Err(err) => Err(err),
            Action::Wait { flight, reused } => {
                match wait_for_flight(&flight, &mut deadline, cancelled) {
                    ShareableContentWait::Done(ShareableContentFlightOutcome::Ready(content)) => {
                        Ok(ShareableContentLookup { content, reused })
                    }
                    ShareableContentWait::Done(ShareableContentFlightOutcome::Failed(err)) => {
                        Err(ShareableContentError::Failed(err))
                    }
                    ShareableContentWait::TimedOut => {
                        self.expire_flight(&flight);
                        Err(ShareableContentError::TimedOut(
                            "SCShareableContent::get timed out: capture deadline expired".into(),
                        ))
                    }
                    ShareableContentWait::Cancelled => Err(ShareableContentError::TimedOut(
                        "SCShareableContent::get timed out: capture superseded".into(),
                    )),
                }
            }
        }
    }

    #[cfg(test)]
    fn get_or_fetch<F>(
        &self,
        thread_name: &str,
        deadline: Option<Instant>,
        cancelled: &AtomicBool,
        fetch: F,
    ) -> Result<ShareableContentLookup<T>, ShareableContentError>
    where
        F: FnOnce() -> Result<Arc<T>, String> + Send + 'static,
    {
        self.get_or_fetch_with(
            thread_name,
            || deadline,
            cancelled,
            Instant::now,
            wait_for_shareable_content_flight,
            fetch,
        )
    }

    /// Evict the cached entry, detach any obsolete in-flight query, and bump
    /// `generation` so any concurrent fetch started before invalidation cannot
    /// write back a stale snapshot or force new callers to block waiting for
    /// it. `self.gate` still prevents duplicate concurrent RPCs and fails fast
    /// while the detached worker remains blocked.
    fn invalidate(&self) {
        let (evicted, detached) = {
            let mut state = lock_shareable_content_state(&self.state);
            state.generation = state.generation.wrapping_add(1);
            (
                state.entry.take().map(|entry| entry.content),
                state.in_flight.take(),
            )
        };
        drop(evicted);
        drop(detached);
    }

    /// Evict the cached entry, detach any obsolete in-flight query, and bump
    /// `generation` only if `stale` is still the stored `Arc`, avoiding
    /// clobbering a newer entry installed concurrently. Returns whether an
    /// entry was removed.
    fn invalidate_if_ptr_eq(&self, stale: &Arc<T>) -> bool {
        let (evicted, detached) = {
            let mut state = lock_shareable_content_state(&self.state);
            let matches = state
                .entry
                .as_ref()
                .is_some_and(|entry| Arc::ptr_eq(&entry.content, stale));
            if matches {
                state.generation = state.generation.wrapping_add(1);
                (
                    state.entry.take().map(|entry| entry.content),
                    state.in_flight.take(),
                )
            } else {
                (None, None)
            }
        };
        let removed = evicted.is_some();
        drop(evicted);
        drop(detached);
        removed
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        lock_shareable_content_state(&self.state).entry.is_none()
    }
}

#[cfg(test)]
fn wait_for_shareable_content_flight<T, D>(
    flight: &ShareableContentFlight<T>,
    deadline: &mut D,
    cancelled: &AtomicBool,
) -> ShareableContentWait<T>
where
    D: FnMut() -> Option<Instant>,
{
    wait_for_shareable_content_flight_until(flight, deadline, cancelled)
}

fn wait_for_shareable_content_flight_until<T, D>(
    flight: &ShareableContentFlight<T>,
    mut deadline: D,
    cancelled: &AtomicBool,
) -> ShareableContentWait<T>
where
    D: FnMut() -> Option<Instant>,
{
    let mut guard = flight
        .outcome
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    loop {
        if let Some(outcome) = guard.as_ref() {
            return ShareableContentWait::Done(outcome.clone());
        }
        // Check `cancelled` (Acquire) before calling `deadline()` so it pairs
        // with `start_or_join_with`'s Release stores of `deadline` then
        // `cancelled = false`.
        if cancelled.load(Ordering::Acquire) {
            return ShareableContentWait::Cancelled;
        }
        let step = match deadline() {
            Some(limit) => match remaining_budget(limit) {
                Some(wait) => wait.min(SHAREABLE_CONTENT_WAIT_POLL_INTERVAL),
                None => return ShareableContentWait::TimedOut,
            },
            None => SHAREABLE_CONTENT_WAIT_POLL_INTERVAL,
        };
        let (next_guard, _) = flight
            .done
            .wait_timeout_while(guard, step, |outcome| {
                outcome.is_none() && !cancelled.load(Ordering::Acquire)
            })
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard = next_guard;
    }
}

fn shareable_content_cache() -> &'static ShareableContentCache<ShareableContentRef> {
    static CACHE: LazyLock<ShareableContentCache<ShareableContentRef>> = LazyLock::new(|| {
        ShareableContentCache::new(
            Arc::clone(&SHAREABLE_CONTENT_GATE),
            SHAREABLE_CONTENT_CACHE_TTL,
        )
    });
    &CACHE
}

fn invalidate_shareable_content_cache() {
    shareable_content_cache().invalidate();
}

#[cfg(test)]
pub(crate) fn shareable_content_cache_is_idle_for_test() -> bool {
    let cache = shareable_content_cache();
    let state = lock_shareable_content_state(&cache.state);
    !SHAREABLE_CONTENT_GATE.is_in_flight() && state.in_flight.is_none() && state.entry.is_none()
}

fn fetch_visible_non_desktop_shareable_content() -> Result<Arc<ShareableContentRef>, String> {
    use screencapturekit::prelude::SCShareableContent;

    SCShareableContent::create()
        .with_exclude_desktop_windows(true)
        .with_on_screen_windows_only(true)
        .get()
        .map(|content| Arc::new(ShareableContentRef::new(content)))
        .map_err(|e| format!("SCShareableContent::get failed: {e}"))
}

enum ShareableWindowMatch<P> {
    Ready(P),
    Missing,
    IdentityMismatch,
}

fn resolve_shareable_window_with<C, P, G, A, I, F, B>(
    identity: WindowCaptureIdentity,
    allow_display_crop: bool,
    mut has_remaining_budget: B,
    mut get_visible: G,
    mut fetch_all: A,
    mut invalidate_visible: I,
    extract: F,
) -> anyhow::Result<ShareableWindowMatch<P>>
where
    G: FnMut() -> anyhow::Result<ShareableContentLookup<C>>,
    A: FnMut() -> anyhow::Result<C>,
    I: FnMut(&Arc<C>, bool),
    F: Fn(&C, bool) -> anyhow::Result<ShareableWindowMatch<P>>,
    B: FnMut() -> bool,
{
    if ShareableContentQuery::for_identity(identity, allow_display_crop)
        == ShareableContentQuery::All
    {
        let content = fetch_all()?;
        return extract(&content, false);
    }

    // Allow at most two reused-snapshot checks (the initial cached/joined
    // snapshot, plus one concurrently installed newer snapshot if
    // pointer-checked invalidation preserved it) before forcing a fresh fetch.
    let mut reused_attempts = 0usize;
    loop {
        let lookup = get_visible()?;
        let outcome = extract(&lookup.content, lookup.reused)?;
        match outcome {
            ShareableWindowMatch::Ready(plan) => return Ok(ShareableWindowMatch::Ready(plan)),
            ShareableWindowMatch::Missing | ShareableWindowMatch::IdentityMismatch
                if lookup.reused && reused_attempts < 2 =>
            {
                invalidate_visible(&lookup.content, reused_attempts >= 1);
                if !has_remaining_budget() {
                    return Ok(outcome);
                }
                reused_attempts += 1;
            }
            ShareableWindowMatch::Missing => {
                if has_remaining_budget() {
                    let fallback = fetch_all()?;
                    return extract(&fallback, false);
                }
                return Ok(ShareableWindowMatch::Missing);
            }
            ShareableWindowMatch::IdentityMismatch => {
                return Ok(ShareableWindowMatch::IdentityMismatch);
            }
        }
    }
}

/// Look up shareable content and build a filter + pixel config for
/// `expected_identity.mode`. Runs outside the cache lock.
fn build_window_capture_plan(
    window_id: u32,
    expected_identity: WindowCaptureIdentity,
) -> anyhow::Result<std::sync::Arc<WindowCapturePlan>> {
    let never_cancelled = AtomicBool::new(false);
    build_window_capture_plan_inner(
        window_id,
        expected_identity,
        expected_identity.mode.allows_display_crop(),
        None,
        &never_cancelled,
    )
}

fn build_window_capture_plan_within(
    window_id: u32,
    expected_identity: WindowCaptureIdentity,
    control: &WindowCaptureFlightControl,
) -> anyhow::Result<std::sync::Arc<WindowCapturePlan>> {
    build_window_capture_plan_inner(
        window_id,
        expected_identity,
        expected_identity.mode.allows_display_crop(),
        Some(control.deadline()),
        control.cancelled(),
    )
}

fn build_window_capture_plan_inner(
    window_id: u32,
    expected_identity: WindowCaptureIdentity,
    allow_display_crop: bool,
    deadline: Option<&WindowCaptureDeadline>,
    cancelled: &AtomicBool,
) -> anyhow::Result<std::sync::Arc<WindowCapturePlan>> {
    use screencapturekit::prelude::{SCContentFilter, SCShareableContent};

    ensure_display_reconfiguration_callback();
    let cache = shareable_content_cache();

    let matched = resolve_shareable_window_with(
        expected_identity,
        allow_display_crop,
        || {
            !cancelled.load(Ordering::Acquire)
                && deadline.is_none_or(|limit| remaining_budget(limit.current()).is_some())
        },
        || {
            if cancelled.load(Ordering::Acquire) {
                return Err(anyhow::Error::new(ShareableContentError::TimedOut(
                    format!(
                        "ScreenCaptureKit window {window_id}: capture deadline expired or superseded"
                    ),
                )));
            }
            cache
                .get_or_fetch_with(
                    "cua-sck-content-fetch",
                    || deadline.map(WindowCaptureDeadline::current),
                    cancelled,
                    Instant::now,
                    |flight, deadline, cancelled| {
                        wait_for_shareable_content_flight_until(flight, deadline, cancelled)
                    },
                    || autoreleasepool(|_| fetch_visible_non_desktop_shareable_content()),
                )
                .map_err(anyhow::Error::new)
        },
        || {
            if cancelled.load(Ordering::Acquire) {
                return Err(anyhow::Error::new(ShareableContentError::TimedOut(
                    format!(
                        "ScreenCaptureKit window {window_id}: capture deadline expired or superseded"
                    ),
                )));
            }
            SCShareableContent::get()
                .map(ShareableContentRef::new)
                .map_err(|e| anyhow::anyhow!("SCShareableContent::get failed: {e}"))
        },
        |stale, force_all| {
            if force_all {
                cache.invalidate();
            } else {
                cache.invalidate_if_ptr_eq(stale);
            }
        },
        |content_ref, reused| {
            let content = content_ref.as_ref();
            let Some(window) = content
                .windows()
                .into_iter()
                .find(|w| w.window_id() == window_id)
            else {
                return Ok(ShareableWindowMatch::Missing);
            };

            let frame = window.frame();
            let is_on_screen = window.is_on_screen();
            let owner_pid = match window
                .owning_application()
                .map(|application| application.process_id())
            {
                Some(pid) => pid,
                None if reused => return Ok(ShareableWindowMatch::IdentityMismatch),
                None => {
                    anyhow::bail!(
                        "ScreenCaptureKit: window id {window_id} has no owning application"
                    );
                }
            };
            let displays = content.displays();
            let (cached_main_display_id, cached_displays) = active_display_snapshot();
            let mut stale_display_cache = false;
            let candidates: Vec<DisplayCandidate> = displays
                .iter()
                .map(|display| {
                    let id = display.display_id();
                    let display_frame = display.frame();
                    let frame_bits = RectBits::from_cg_rect(display_frame);
                    if let Some(cached) = cached_displays.iter().find(|c| c.display_id == id) {
                        if RectBits::from_cg_rect(cached.frame) == frame_bits {
                            return *cached;
                        }
                        stale_display_cache = true;
                    }
                    display_candidate_from_id_and_frame(id, display_frame)
                })
                .collect();
            let main_display_id = if stale_display_cache {
                invalidate_active_display_cache();
                if reused {
                    return Ok(ShareableWindowMatch::IdentityMismatch);
                }
                current_main_display_id()
            } else {
                cached_main_display_id
            };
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
                return Ok(ShareableWindowMatch::IdentityMismatch);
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
            let (width_pts, height_pts) = if source_rect.is_none() {
                desktop_independent_content_size(window_id, frame, filter.content_rect())?
            } else {
                (frame.size.width, frame.size.height)
            };

            let out_w = rounded_pixel_dim(width_pts * scale, "width")?;
            let out_h = rounded_pixel_dim(height_pts * scale, "height")?;

            let config = window_capture_config_for_rect(out_w, out_h, source_rect);

            Ok(ShareableWindowMatch::Ready(std::sync::Arc::new(
                WindowCapturePlan {
                    verified_snapshot: AtomicBool::new(false),
                    filter,
                    config,
                    identity: expected_identity,
                    source_rect,
                },
            )))
        },
    )?;

    match matched {
        ShareableWindowMatch::Ready(plan) => Ok(plan),
        ShareableWindowMatch::Missing => anyhow::bail!(
            "ScreenCaptureKit: window id {window_id} not found in shareable content \
             (closed, not capturable, or no longer listed)"
        ),
        ShareableWindowMatch::IdentityMismatch => anyhow::bail!(
            "ScreenCaptureKit: window id {window_id} changed identity while capture was prepared"
        ),
    }
}

/// Largest difference, in points, between a desktop-independent filter's
/// content rect and the window frame that still counts as the same surface
/// (sub-point rounding of fractional window geometry).
const CONTENT_RECT_FRAME_TOLERANCE_PTS: f64 = 1.0;

/// The point size a desktop-independent window capture is configured to.
///
/// `frame` is the window frame already matched against WindowServer through
/// the capture identity. ScreenCaptureKit captures the filter's content rect,
/// so a content rect of another size would produce a crop or a composite of a
/// different surface, never the window: refuse the plan, and the
/// `screencapture` and SkyLight fallbacks capture the whole window instead.
fn desktop_independent_content_size(
    window_id: u32,
    frame: screencapturekit::cg::CGRect,
    content_rect: screencapturekit::cg::CGRect,
) -> anyhow::Result<(f64, f64)> {
    if !content_rect_usable(frame) {
        anyhow::bail!(
            "ScreenCaptureKit: window id {window_id} has invalid window frame size {}x{} pt",
            frame.size.width,
            frame.size.height
        );
    }
    if !content_rect_usable(content_rect) {
        return Ok((frame.size.width, frame.size.height));
    }
    let width_delta = (content_rect.size.width - frame.size.width).abs();
    let height_delta = (content_rect.size.height - frame.size.height).abs();
    // Positive <= check so NaN and non-finite deltas fail closed.
    let within_tolerance = width_delta <= CONTENT_RECT_FRAME_TOLERANCE_PTS
        && height_delta <= CONTENT_RECT_FRAME_TOLERANCE_PTS;
    if !within_tolerance {
        anyhow::bail!(
            "ScreenCaptureKit: window id {window_id} filter content rect is {:.2}x{:.2} pt \
             but the window frame is {:.2}x{:.2} pt; capturing it would return a different \
             surface, not the window",
            content_rect.size.width,
            content_rect.size.height,
            frame.size.width,
            frame.size.height
        );
    }
    Ok((content_rect.size.width, content_rect.size.height))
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

/// Configuration that has ScreenCaptureKit scale a window down to `max_dim`
/// (`0`: no cap) on the GPU, or `None` to capture at native size.
///
/// The output size is the one [`CapturedImage::encode`] would resize to, and
/// the exact source rect is stretched over all of it. So a pixel maps back to
/// the window exactly as after that resize, with no letterbox from the rounded
/// aspect ratio. A `desktopIndependentWindow:` filter names no source rect:
/// ScreenCaptureKit picks the area it scales, which can include more than the
/// window, so those frames stay native.
fn downscaled_window_config(
    native_size: (u32, u32),
    source_rect: Option<screencapturekit::cg::CGRect>,
    max_dim: u32,
) -> Option<screencapturekit::prelude::SCStreamConfiguration> {
    let source_rect = source_rect?;
    let size = capped_dimensions(native_size.0, native_size.1, max_dim);
    (size != native_size).then(|| {
        window_capture_config_for_rect(size.0, size.1, Some(source_rect))
            .with_preserves_aspect_ratio(false)
    })
}

/// Single-frame capture from an existing plan, kept as raw RGBA pixels and
/// scaled down to `max_dim` (`0`: native size) where the plan allows it.
///
/// https://developer.apple.com/documentation/screencapturekit/scscreenshotmanager
fn capture_window_from_plan(
    window_id: u32,
    plan: &WindowCapturePlan,
    max_dim: u32,
) -> anyhow::Result<CapturedWindow> {
    use screencapturekit::screenshot_manager::SCScreenshotManager;

    // The plan stays valid for every size: only the output configuration
    // depends on `max_dim`, and it is built per capture.
    let native_size = (plan.config.width(), plan.config.height());
    let downscaled = downscaled_window_config(native_size, plan.source_rect, max_dim);
    let config = downscaled.as_ref().unwrap_or(&plan.config);
    let image = SCScreenshotManager::capture_image(&plan.filter, config).map_err(|e| {
        anyhow::anyhow!("SCScreenshotManager::capture_image failed for window {window_id}: {e}")
    })?;

    let frame = cgimage_to_rgba(&image, &format!("window {window_id}"))?;
    // Vouch for the native size only when the frame came back as requested.
    // Any other size is checked against the window bounds like a native frame.
    let as_requested = (frame.width, frame.height) == (config.width(), config.height());
    Ok(CapturedWindow {
        image: CapturedImage::Rgba(frame),
        native_size: (downscaled.is_some() && as_requested).then_some(native_size),
        verified_window: None,
    })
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
    Matched(CapturedWindow),
    Changed(WindowCaptureIdentity),
}

impl CaptureIdentityValidation {
    fn has_verified_pixels(&self) -> bool {
        matches!(self, Self::Matched(window) if !window.image.is_empty() && !is_fully_transparent_image(&window.image))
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
    C: FnOnce() -> anyhow::Result<CapturedWindow>,
    I: FnOnce() -> anyhow::Result<(
        Option<crate::windows::WindowDescription>,
        WindowCaptureIdentity,
    )>,
{
    let captured = capture()?;
    let (verified_window, actual_identity) = current_identity()?;
    if actual_identity == expected_identity {
        Ok(CaptureIdentityValidation::Matched(CapturedWindow {
            verified_window,
            ..captured
        }))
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
        CaptureIdentityValidation::Matched(ref window)
            if uses_display_crop && is_fully_transparent_image(&window.image) =>
        {
            fallback()
        }
        other => Ok(other),
    }
}

fn capture_window_from_plan_validated(
    window_id: u32,
    plan: &WindowCapturePlan,
    max_dim: u32,
) -> anyhow::Result<CaptureIdentityValidation> {
    let result = capture_then_validate_identity(
        plan.identity,
        || capture_window_from_plan(window_id, plan, max_dim),
        || {
            current_window_capture_description_and_identity(window_id, plan.identity.mode)
                .map(|(info, identity)| (Some(info), identity))
        },
    )?;
    plan.verified_snapshot
        .store(result.has_verified_pixels(), Ordering::Relaxed);
    Ok(result)
}

#[cfg(test)]
fn should_skip_sck_capture(cancelled: &AtomicBool, deadline: Instant, now: Instant) -> bool {
    cancelled.load(Ordering::Acquire) || remaining_budget_at(deadline, now).is_none()
}

fn should_skip_sck_capture_with_waiters(
    cancelled: &AtomicBool,
    waiters: &AtomicUsize,
    deadline: impl FnOnce() -> Instant,
    now: Instant,
) -> bool {
    // Load `waiters` (Acquire) before `cancelled` or `deadline()` so it pairs
    // with `start_or_join_with`'s Release stores of `deadline`,
    // `cancelled = false`, and `waiters = len`.
    if waiters.load(Ordering::Acquire) == 0 {
        cancelled.load(Ordering::Acquire) || remaining_budget_at(deadline(), now).is_none()
    } else {
        remaining_budget_at(deadline(), now).is_none()
    }
}

fn capture_snapshot_from_plan_validated(
    window_id: u32,
    plan: &std::sync::Arc<WindowCapturePlan>,
    max_dim: u32,
    control: &WindowCaptureFlightControl,
) -> anyhow::Result<CaptureIdentityValidation> {
    let outcome = capture_window_from_plan_validated(window_id, plan, max_dim)?;
    capture_with_transparent_fallback(plan.source_rect.is_some(), outcome, || {
        if control.should_skip(Instant::now()) {
            return Err(capture_flight_aborted(format!(
                "display-cropped capture of window {window_id} was fully transparent; \
                 capture deadline expired before desktop-independent fallback"
            )));
        }
        tracing::debug!(
            window_id,
            "display-cropped window capture returned a fully transparent frame; \
             falling back to desktopIndependentWindow filter"
        );
        evict_window_capture_plan_with_policy(
            window_id,
            WindowCaptureMode::Snapshot,
            plan,
            PlanEvictionInvalidation::KeepCurrentFlight,
        );
        let fallback_plan = build_window_capture_plan_inner(
            window_id,
            plan.identity,
            false,
            Some(control.deadline()),
            control.cancelled(),
        )
        .map_err(|error| {
            error.context(format!(
                "display-cropped capture of window {window_id} was fully transparent; \
                 desktop-independent fallback plan failed"
            ))
        })?;
        if control.should_skip(Instant::now()) {
            return Err(capture_flight_aborted(format!(
                "display-cropped capture of window {window_id} was fully transparent; \
                 capture deadline expired before desktop-independent capture"
            )));
        }
        let fallback = capture_window_from_plan_validated(window_id, &fallback_plan, max_dim);
        let fallback_outcome = fallback.map_err(|error| {
            anyhow::anyhow!(
                "display-cropped capture of window {window_id} was fully transparent; \
                 desktop-independent fallback capture failed: {error:#}"
            )
        })?;
        if let CaptureIdentityValidation::Matched(ref window) = fallback_outcome {
            if !is_fully_transparent_image(&window.image) {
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PlanEvictionInvalidation {
    /// Active flight is replacing a stale plan for its own unchanged identity
    /// (or unwinding on a synthetic deadline/cancel abort); keep its own
    /// coalescing slot intact.
    KeepCurrentFlight,
    /// Invalidate the active snapshot flight for `window_id` only if this plan
    /// was still cached.
    IfRemoved,
    /// Window identity mutated mid-flight; invalidate the active snapshot
    /// flight for `window_id` even if the stale plan was already evicted.
    Unconditional,
}

fn evict_cached_plan_with<P, T>(
    cache: &Mutex<TimedCache<WindowPlanCacheKey, std::sync::Arc<P>>>,
    coordinator: &WindowCaptureCoordinator<T>,
    window_id: u32,
    mode: WindowCaptureMode,
    plan: &std::sync::Arc<P>,
    invalidation: PlanEvictionInvalidation,
) -> bool
where
    T: Send + Sync + 'static,
{
    let removed = {
        let mut guard = cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.remove_if(&(window_id, mode), |stored| {
            std::sync::Arc::ptr_eq(stored, plan)
        })
    };
    if mode == WindowCaptureMode::Snapshot
        && matches!(
            (invalidation, removed),
            (PlanEvictionInvalidation::Unconditional, _)
                | (PlanEvictionInvalidation::IfRemoved, true)
        )
    {
        coordinator.invalidate_for(window_id);
    }
    removed
}

fn evict_window_capture_plan_with_policy(
    window_id: u32,
    mode: WindowCaptureMode,
    plan: &std::sync::Arc<WindowCapturePlan>,
    invalidation: PlanEvictionInvalidation,
) {
    evict_cached_plan_with(
        window_plan_cache(),
        window_capture_coordinator(),
        window_id,
        mode,
        plan,
        invalidation,
    );
}

fn evict_window_capture_plan(
    window_id: u32,
    mode: WindowCaptureMode,
    plan: &std::sync::Arc<WindowCapturePlan>,
) {
    evict_window_capture_plan_with_policy(
        window_id,
        mode,
        plan,
        PlanEvictionInvalidation::IfRemoved,
    );
}

/// A successful capture discovered that the window mutated. Rebuild once for
/// the observed identity; a second mutation fails closed so stale bytes can
/// never escape and the shell compatibility path can take over.
#[allow(clippy::too_many_arguments)]
fn retry_after_identity_change(
    window_id: u32,
    stale_plan: &std::sync::Arc<WindowCapturePlan>,
    actual_identity: WindowCaptureIdentity,
    max_dim: u32,
    control: &WindowCaptureFlightControl,
) -> anyhow::Result<CapturedWindow> {
    if control.should_skip(Instant::now()) {
        evict_window_capture_plan_with_policy(
            window_id,
            stale_plan.identity.mode,
            stale_plan,
            PlanEvictionInvalidation::Unconditional,
        );
        return Err(capture_flight_aborted(format!(
            "ScreenCaptureKit: window id {window_id} changed identity and capture deadline expired before retry"
        )));
    }
    let mode = actual_identity.mode;
    evict_window_capture_plan_with_policy(
        window_id,
        stale_plan.identity.mode,
        stale_plan,
        PlanEvictionInvalidation::Unconditional,
    );
    invalidate_shareable_content_cache();
    let rebuilt = build_window_capture_plan_within(window_id, actual_identity, control)?;
    {
        let mut cache = lock_window_plan_cache();
        cache.insert_at(
            (window_id, mode),
            std::sync::Arc::clone(&rebuilt),
            Instant::now(),
        );
    }
    if control.should_skip(Instant::now()) {
        return Err(capture_flight_aborted(format!(
            "ScreenCaptureKit: window id {window_id} changed identity and capture deadline expired or was superseded before retry"
        )));
    }
    match capture_snapshot_from_plan_validated(window_id, &rebuilt, max_dim, control) {
        Ok(CaptureIdentityValidation::Matched(window)) => Ok(window),
        Ok(CaptureIdentityValidation::Changed(_)) => {
            evict_window_capture_plan_with_policy(
                window_id,
                mode,
                &rebuilt,
                PlanEvictionInvalidation::Unconditional,
            );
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
/// 60-second filter/config plan cache.
fn screenshot_window_bytes_sck_inner(
    window_id: u32,
    preflight: Option<crate::windows::WindowDescription>,
    max_dim: u32,
    control: &WindowCaptureFlightControl,
) -> anyhow::Result<CapturedWindow> {
    let mode = WindowCaptureMode::Snapshot;
    let identity = resolve_window_capture_identity_with(
        window_id,
        preflight.as_ref(),
        |desc| window_capture_identity(desc, mode),
        || current_window_capture_identity(window_id, mode),
    )?;
    let cached = {
        let mut cache = lock_window_plan_cache();
        cache.get_cloned_at(&(window_id, mode), Instant::now())
    };

    if let Some(plan) = cached {
        if plan.identity != identity {
            evict_window_capture_plan_with_policy(
                window_id,
                mode,
                &plan,
                PlanEvictionInvalidation::KeepCurrentFlight,
            );
        } else {
            if control.should_skip(Instant::now()) {
                return Err(capture_flight_aborted(format!(
                    "ScreenCaptureKit window {window_id}: capture deadline expired"
                )));
            }
            match capture_snapshot_from_plan_validated(window_id, &plan, max_dim, control) {
                Ok(CaptureIdentityValidation::Matched(window)) => return Ok(window),
                Ok(CaptureIdentityValidation::Changed(actual_identity)) => {
                    return retry_after_identity_change(
                        window_id,
                        &plan,
                        actual_identity,
                        max_dim,
                        control,
                    );
                }
                Err(first_err) => {
                    // Drop only this Arc if it is still the cached value,
                    // keeping this flight joinable while rebuilding for its own
                    // unchanged identity.
                    evict_window_capture_plan_with_policy(
                        window_id,
                        mode,
                        &plan,
                        PlanEvictionInvalidation::KeepCurrentFlight,
                    );
                    if control.should_skip(Instant::now()) {
                        return Err(capture_flight_aborted(format!(
                            "ScreenCaptureKit window {window_id}: cached plan capture failed: \
                             {first_err:#}; capture deadline expired before rebuild"
                        )));
                    }

                    invalidate_shareable_content_cache();
                    let rebuilt =
                        match build_window_capture_plan_within(window_id, identity, control) {
                            Ok(plan) => plan,
                            Err(build_err) => {
                                return Err(build_err.context(format!(
                                "ScreenCaptureKit window {window_id}: cached plan capture failed: \
                             {first_err:#}; rebuild failed"
                            )));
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
                    if control.should_skip(Instant::now()) {
                        return Err(capture_flight_aborted(format!(
                            "ScreenCaptureKit window {window_id}: cached plan capture failed: \
                             {first_err:#}; capture deadline expired or was superseded before retry"
                        )));
                    }
                    match capture_snapshot_from_plan_validated(
                        window_id, &rebuilt, max_dim, control,
                    ) {
                        Ok(CaptureIdentityValidation::Matched(window)) => return Ok(window),
                        Ok(CaptureIdentityValidation::Changed(_)) => {
                            evict_window_capture_plan_with_policy(
                                window_id,
                                mode,
                                &rebuilt,
                                PlanEvictionInvalidation::Unconditional,
                            );
                            return Err(anyhow::anyhow!(
                                "ScreenCaptureKit window {window_id}: cached plan capture failed: \
                             {first_err:#}; window changed identity during retry"
                            ));
                        }
                        Err(retry_err) => {
                            let policy = if is_synthetic_deadline_or_cancel_abort(&retry_err) {
                                PlanEvictionInvalidation::KeepCurrentFlight
                            } else {
                                PlanEvictionInvalidation::IfRemoved
                            };
                            evict_window_capture_plan_with_policy(
                                window_id, mode, &rebuilt, policy,
                            );
                            return Err(retry_err.context(format!(
                                "ScreenCaptureKit window {window_id}: cached plan capture failed: \
                             {first_err:#}; retry after rebuild failed"
                            )));
                        }
                    }
                }
            }
        }
    }

    if control.should_skip(Instant::now()) {
        return Err(capture_flight_aborted(format!(
            "ScreenCaptureKit window {window_id}: capture deadline expired"
        )));
    }

    // Cache miss: build outside the lock, then insert, then capture.
    // Failed builds are never inserted. If the caller already timed out or was
    // superseded before `SCScreenshotManager`, keep the valid plan cached and
    // skip issuing a capture that will be discarded.
    let plan = build_window_capture_plan_within(window_id, identity, control)?;
    {
        let mut cache = lock_window_plan_cache();
        cache.insert_at(
            (window_id, mode),
            std::sync::Arc::clone(&plan),
            Instant::now(),
        );
    }
    if control.should_skip(Instant::now()) {
        return Err(capture_flight_aborted(format!(
            "ScreenCaptureKit window {window_id}: capture deadline expired or was superseded before screenshot"
        )));
    }
    match capture_snapshot_from_plan_validated(window_id, &plan, max_dim, control) {
        Ok(CaptureIdentityValidation::Matched(window)) => Ok(window),
        Ok(CaptureIdentityValidation::Changed(actual_identity)) => {
            retry_after_identity_change(window_id, &plan, actual_identity, max_dim, control)
        }
        Err(error) => {
            let policy = if is_synthetic_deadline_or_cancel_abort(&error) {
                PlanEvictionInvalidation::KeepCurrentFlight
            } else {
                PlanEvictionInvalidation::IfRemoved
            };
            evict_window_capture_plan_with_policy(window_id, mode, &plan, policy);
            Err(error)
        }
    }
}

fn map_sck_worker_error(window_id: u32, error: NativeWorkerError) -> BackendAttemptError {
    let outcome = error.outcome();
    let detail = error.into_anyhow();
    BackendAttemptError {
        outcome,
        error: anyhow::anyhow!(
            "ScreenCaptureKit capture failed for window {window_id}: {detail:#}; \
             using shell fallback"
        ),
    }
}

fn map_skylight_worker_error(error: NativeWorkerError) -> BackendAttemptError {
    BackendAttemptError {
        outcome: error.outcome(),
        error: error.into_anyhow(),
    }
}

/// Bound the dependency's synchronous callback wrappers without permitting an
/// unbounded number of detached workers. Ownership of the gate permit and all
/// ScreenCaptureKit/CF objects stays on the worker until it really returns.
///
/// Transient timeouts intentionally preserve `WINDOW_PLAN_CACHE`: every lookup
/// validates exact bit-level `WindowCaptureIdentity` and per-window capture
/// errors evict only that window's entry, so keeping the plan avoids repeating
/// `SCShareableContent` enumeration on the next retry.
fn screenshot_window_bytes_sck_within(
    window_id: u32,
    preflight: Option<crate::windows::WindowDescription>,
    max_dim: u32,
    deadline: Instant,
) -> Result<CapturedWindow, BackendAttemptError> {
    let started = Instant::now();
    if remaining_budget_at(deadline, started).is_none() {
        return Err(map_sck_worker_error(
            window_id,
            NativeWorkerError::TimedOut("ScreenCaptureKit capture timed out after 0 ms".into()),
        ));
    }
    let captured = receive_window_capture_with_retry(window_id, deadline, started, |limit, tx| {
        window_capture_coordinator().start_or_join_sck(
            window_id,
            preflight.clone(),
            max_dim,
            limit,
            move |result| {
                let _ = tx.send(result);
            },
        )
    })?;
    CAPTURE_WARMUP.mark_ready(elapsed_ms(started));
    Ok(captured)
}

fn receive_window_capture_with_retry<T, S>(
    window_id: u32,
    deadline: Instant,
    started: Instant,
    mut start: S,
) -> Result<T, BackendAttemptError>
where
    T: Clone + Send + Sync + 'static,
    S: FnMut(
        Instant,
        std::sync::mpsc::Sender<Result<Arc<T>, SharedBackendError>>,
    ) -> Result<WindowCaptureWaiter<T>, BackendAttemptError>,
{
    let mut retried_after_abort = false;
    loop {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut handle = start(deadline, tx)?;
        let received = match remaining_budget(deadline) {
            Some(wait) => rx.recv_timeout(wait).ok(),
            None => rx.try_recv().ok(),
        };
        match received {
            Some(Ok(shared)) => {
                handle.complete();
                return Ok(Arc::try_unwrap(shared).unwrap_or_else(|shared| (*shared).clone()));
            }
            Some(Err(err))
                if err.retry_after_abort
                    && !retried_after_abort
                    && remaining_budget(deadline).is_some() =>
            {
                handle.complete();
                retried_after_abort = true;
                continue;
            }
            Some(Err(err)) => {
                handle.complete();
                return Err(err.into_attempt_error());
            }
            None => {
                handle.expire();
                let ms = elapsed_ms(started);
                return Err(map_sck_worker_error(
                    window_id,
                    NativeWorkerError::TimedOut(format!(
                        "ScreenCaptureKit capture timed out after {ms} ms"
                    )),
                ));
            }
        }
    }
}

struct CachedWindowParent {
    pid: i32,
    windows_epoch: u64,
    fetched_at: Instant,
    /// Cached `query_window_parent` result, including `None` (unavailable or
    /// omitted by WindowServer, which stays fail-closed until invalidated or
    /// the TTL expires).
    parent: Option<Option<u32>>,
}

struct WindowParentCache {
    generation: u64,
    entries: HashMap<u32, CachedWindowParent>,
}

impl WindowParentCache {
    fn new() -> Self {
        Self {
            generation: 0,
            entries: HashMap::new(),
        }
    }

    fn invalidate_all(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.entries.clear();
    }

    fn invalidate_window(&mut self, window_id: u32) {
        self.generation = self.generation.wrapping_add(1);
        self.entries.remove(&window_id);
    }
}

fn window_parent_cache() -> &'static Mutex<WindowParentCache> {
    static CACHE: OnceLock<Mutex<WindowParentCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(WindowParentCache::new()))
}

pub(crate) fn invalidate_window_parent_cache() {
    window_parent_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .invalidate_all();
    invalidate_window_capture_flights();
}

pub(crate) fn invalidate_window_parent(window_id: u32) {
    if window_id != 0 {
        window_parent_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .invalidate_window(window_id);
        invalidate_window_capture_flights_for(window_id);
    }
}

const WINDOW_PARENT_CACHE_TTL: Duration = Duration::from_secs(5);
const WINDOW_PARENT_CACHE_CONNECTED_TTL: Duration = Duration::from_secs(60);
const MAX_WINDOW_PARENT_CACHE_ENTRIES: usize = 64;

fn window_parent_cache_ttl(connected: bool) -> Duration {
    if connected {
        WINDOW_PARENT_CACHE_CONNECTED_TTL
    } else {
        WINDOW_PARENT_CACHE_TTL
    }
}

fn cached_window_parent_with(
    cache: &Mutex<WindowParentCache>,
    window_id: u32,
    pid: i32,
    windows_epoch: u64,
    ttl: Duration,
    now: Instant,
    query: impl FnOnce(u32) -> Option<Option<u32>>,
) -> Option<Option<u32>> {
    let start_generation = {
        let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.entries.get(&window_id) {
            if entry.pid == pid
                && entry.windows_epoch == windows_epoch
                && now
                    .checked_duration_since(entry.fetched_at)
                    .unwrap_or(Duration::ZERO)
                    < ttl
            {
                return entry.parent;
            }
        }
        guard.generation
    };
    let result = query(window_id);
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    if guard.generation == start_generation {
        if !guard.entries.contains_key(&window_id)
            && guard.entries.len() >= MAX_WINDOW_PARENT_CACHE_ENTRIES
        {
            if let Some((&oldest, _)) = guard
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.fetched_at)
            {
                guard.entries.remove(&oldest);
            }
        }
        guard.entries.insert(
            window_id,
            CachedWindowParent {
                pid,
                windows_epoch,
                fetched_at: now,
                parent: result,
            },
        );
    }
    result
}

/// Look up `window`'s WindowServer parent id via the `(window_id, pid,
/// windows_epoch)` cache without guessing from the window title, so titled
/// AppKit/Chromium/Electron child and modal windows still get accurate
/// parent checks (#9254).
pub(crate) fn query_window_parent_cached(
    window: &crate::windows::WindowDescription,
) -> Option<Option<u32>> {
    let snap = cua_driver_core::desktop_state::desktop().snapshot();
    cached_window_parent_with(
        window_parent_cache(),
        window.window_id,
        window.pid,
        snap.windows_epoch,
        window_parent_cache_ttl(snap.connected),
        Instant::now(),
        crate::input::skylight::query_window_parent,
    )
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
    let (main_display_id, candidates) = active_display_snapshot();
    let size = computed_window_size_in(window, &candidates, main_display_id, |display_id| {
        candidates
            .iter()
            .find(|candidate| candidate.display_id == display_id)
            .and_then(|candidate| candidate.known_scale)
    })?;
    // Attached sheets and child windows, and Open/Save panels, are the
    // surfaces a capture has shown as something other than their bounds
    // (#2237, #9254).
    let certain = window_size_is_certain(
        || query_window_parent_cached(window),
        || crate::windows::on_current_space_for_description(window),
        || crate::windows::is_open_save_panel(window),
        || refuse_without_direct_capture_consent().is_ok(),
        crate::permissions::status::screen_recording_granted_cached,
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
        None,
        0,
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

/// Minimum total remaining budget required to spawn `/usr/sbin/screencapture`
/// ahead of SkyLight after a fast non-timeout ScreenCaptureKit failure.
const MIN_SCREENCAPTURE_FALLBACK_BUDGET: Duration = Duration::from_millis(1_500);

fn should_skip_screencapture_fallback(
    sck_outcome: Option<CaptureAttemptOutcome>,
    remaining: Duration,
    has_following_fallback: bool,
) -> Option<(CaptureAttemptOutcome, &'static str)> {
    if matches!(
        sck_outcome,
        Some(CaptureAttemptOutcome::Timeout | CaptureAttemptOutcome::Stalled)
    ) {
        return Some((
            CaptureAttemptOutcome::SkippedBudget,
            "skipped screencapture after ScreenCaptureKit timeout or stall",
        ));
    }
    if has_following_fallback && remaining < MIN_SCREENCAPTURE_FALLBACK_BUDGET {
        return Some((
            CaptureAttemptOutcome::SkippedBudget,
            "insufficient remaining budget for screencapture subprocess",
        ));
    }
    None
}

fn skipped_screencapture_attempt(
    shell_disabled: bool,
    outcome: CaptureAttemptOutcome,
    reason: &'static str,
) -> (CaptureAttempt, String) {
    if shell_disabled {
        let detail = screencapture_command(true)
            .expect_err("disabled returns error")
            .to_string();
        let attempt = CaptureAttempt {
            backend: CaptureBackend::Screencapture,
            ms: 0,
            outcome: CaptureAttemptOutcome::Disabled,
            retake: false,
            detail: Some(detail.clone()),
        };
        return (
            attempt,
            format!("{}: {detail}", CaptureBackend::Screencapture.label()),
        );
    }
    let attempt = CaptureAttempt {
        backend: CaptureBackend::Screencapture,
        ms: 0,
        outcome,
        retake: false,
        detail: Some(reason.into()),
    };
    (
        attempt,
        format!("{}: {reason}", CaptureBackend::Screencapture.label()),
    )
}

type RaceBackendResult = Result<CapturedWindow, BackendAttemptError>;
type SharedRaceBackendResult = Result<Arc<CapturedWindow>, BackendAttemptError>;

enum RaceEvent {
    Sck(SharedRaceBackendResult),
    SckRetry(BackendAttemptError),
    Skylight(RaceBackendResult),
}

enum RaceWait {
    Event(RaceEvent),
    Timeout,
}

fn map_sck_race_event(result: Result<Arc<CapturedWindow>, SharedBackendError>) -> RaceEvent {
    match result {
        Ok(captured) => RaceEvent::Sck(Ok(captured)),
        Err(err) if err.retry_after_abort => RaceEvent::SckRetry(err.into_attempt_error()),
        Err(err) => RaceEvent::Sck(Err(err.into_attempt_error())),
    }
}

fn spawn_sck_window_worker(
    window_id: u32,
    preflight: Option<crate::windows::WindowDescription>,
    max_dim: u32,
    deadline: Instant,
    sender: std::sync::mpsc::Sender<RaceEvent>,
) -> Result<SckFlight, BackendAttemptError> {
    let waiter = window_capture_coordinator().start_or_join_sck(
        window_id,
        preflight,
        max_dim,
        deadline,
        move |result| {
            let _ = sender.send(map_sck_race_event(result));
        },
    )?;
    Ok(SckFlight::Coalesced(waiter))
}

fn spawn_skylight_window_worker(
    window_id: u32,
    expected_bounds: Option<crate::windows::WindowBounds>,
    sender: std::sync::mpsc::Sender<RaceEvent>,
) -> Result<SingleFlightFlight, BackendAttemptError> {
    SKYLIGHT_CAPTURE_GATE
        .spawn(
            "cua-skylight-window-capture",
            sender,
            |result| {
                let mapped = match result {
                    Some(Ok(image)) => Ok(CapturedWindow::unverified(image)),
                    Some(Err(err)) => {
                        Err(map_skylight_worker_error(NativeWorkerError::Failed(err)))
                    }
                    None => Err(map_skylight_worker_error(map_unanswered_worker(
                        "SkyLight",
                        Unanswered::Lost,
                    ))),
                };
                RaceEvent::Skylight(mapped)
            },
            move |_| {
                autoreleasepool(|_| {
                    screenshot_window_bytes_skylight_for_bounds(window_id, expected_bounds.as_ref())
                })
            },
        )
        .map_err(|err| map_skylight_worker_error(map_unanswered_worker("SkyLight", err)))
}

fn failed_window_capture_outcome(
    window_id: u32,
    off_space: bool,
    started: Instant,
    now: Instant,
    attempts: Vec<CaptureAttempt>,
    mut errors: Vec<String>,
) -> WindowCaptureOutcome {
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
        native_size: None,
        backend: None,
        verified_window: None,
        timed_out,
        elapsed_ms: elapsed_ms_at(started, now),
        attempts,
    }
}

fn sck_timeout_or_stall_outcome(
    window_id: u32,
    shell_disabled: bool,
    started: Instant,
    now: Instant,
    sck_attempt: CaptureAttempt,
    sck_error: String,
) -> WindowCaptureOutcome {
    let (shell_attempt, shell_error) = skipped_screencapture_attempt(
        shell_disabled,
        CaptureAttemptOutcome::SkippedBudget,
        "skipped screencapture after ScreenCaptureKit timeout or stall",
    );
    failed_window_capture_outcome(
        window_id,
        false,
        started,
        now,
        vec![
            sck_attempt,
            shell_attempt,
            CaptureAttempt {
                backend: CaptureBackend::Skylight,
                ms: 0,
                outcome: CaptureAttemptOutcome::SkippedBudget,
                retake: false,
                detail: Some("skipped SkyLight after ScreenCaptureKit timeout or stall".into()),
            },
        ],
        vec![sck_error, shell_error],
    )
}

fn record_backend_failure(
    backend: CaptureBackend,
    ms: u64,
    result: Result<(), BackendAttemptError>,
) -> (CaptureAttempt, String) {
    match result {
        Ok(()) => {
            let message = format!("{} produced empty bytes", backend.label());
            (
                CaptureAttempt {
                    backend,
                    ms,
                    outcome: CaptureAttemptOutcome::Empty,
                    retake: false,
                    detail: Some(message.clone()),
                },
                message,
            )
        }
        Err(err) => {
            let detail = format!("{:#}", err.error);
            (
                CaptureAttempt {
                    backend,
                    ms,
                    outcome: err.outcome,
                    retake: false,
                    detail: Some(detail.clone()),
                },
                format!("{}: {detail}", backend.label()),
            )
        }
    }
}

fn capture_on_space(
    window_id: u32,
    shell_disabled: bool,
    preflight: Option<crate::windows::WindowDescription>,
    max_dim: u32,
    deadline: Instant,
) -> WindowCaptureOutcome {
    let started = Instant::now();
    let (tx, rx) = std::sync::mpsc::channel::<RaceEvent>();
    let sck_tx = tx.clone();
    let sky_tx = tx;
    let outcome = capture_on_space_with(
        window_id,
        shell_disabled,
        deadline,
        Instant::now,
        |until| match remaining_budget(until) {
            Some(wait) => match rx.recv_timeout(wait) {
                Ok(event) => RaceWait::Event(event),
                Err(
                    std::sync::mpsc::RecvTimeoutError::Timeout
                    | std::sync::mpsc::RecvTimeoutError::Disconnected,
                ) => RaceWait::Timeout,
            },
            None => match rx.try_recv() {
                Ok(event) => RaceWait::Event(event),
                Err(_) => RaceWait::Timeout,
            },
        },
        move |wid, full_deadline| {
            spawn_sck_window_worker(
                wid,
                preflight.clone(),
                max_dim,
                full_deadline,
                sck_tx.clone(),
            )
        },
        screenshot_window_bytes_shell_within,
        // On-Space SkyLight is the terminal backend (no SCK or `screencapture`
        // follows). Pass `None` so terminal validation runs against live bounds
        // in `verified_capture` / `px_frame::resolve_frame_for_info_with`,
        // preserving one-shot retake, `px_frame_mismatch`, and cache
        // invalidation without rejecting resized windows against
        // `CachedPreflight::Stale` bounds.
        move |wid, _deadline| spawn_skylight_window_worker(wid, None, sky_tx),
    );
    if outcome.backend == Some(CaptureBackend::Screencapturekit) && outcome.result.is_ok() {
        CAPTURE_WARMUP.mark_ready(elapsed_ms(started));
    }
    outcome
}

/// On-Space window capture under one monotonic `deadline`.
///
/// Waits exclusively on ScreenCaptureKit for the full capture deadline while
/// it is actively running (both content resolution and screenshot capture)
/// without launching a speculative concurrent SkyLight worker that would double
/// WindowServer capture load. If ScreenCaptureKit fails fast with a non-timeout,
/// non-stall error, returns an empty frame, or cannot start because its gate is
/// actively busy with a different request, the `screencapture` compatibility
/// subprocess runs when eligible and sufficient budget remains, followed by
/// SkyLight. On `Timeout` or `Stalled`, both `screencapture` and SkyLight are
/// skipped so a saturated WindowServer is not given another blocking capture.
#[allow(clippy::too_many_arguments)]
fn capture_on_space_with<C, W, N, F, S>(
    window_id: u32,
    shell_disabled: bool,
    deadline: Instant,
    mut clock: C,
    mut wait_until: W,
    mut start_sck: N,
    run_shell: F,
    start_skylight: S,
) -> WindowCaptureOutcome
where
    C: FnMut() -> Instant,
    W: FnMut(Instant) -> RaceWait,
    N: FnMut(u32, Instant) -> Result<SckFlight, BackendAttemptError>,
    F: FnOnce(u32, Instant) -> Result<CapturedImage, BackendAttemptError>,
    S: FnOnce(u32, Instant) -> Result<SingleFlightFlight, BackendAttemptError>,
{
    let started = clock();
    if remaining_budget_at(deadline, started).is_none() {
        let attempts = [
            CaptureBackend::Screencapturekit,
            CaptureBackend::Screencapture,
            CaptureBackend::Skylight,
        ]
        .into_iter()
        .map(|backend| CaptureAttempt {
            backend,
            ms: 0,
            outcome: CaptureAttemptOutcome::SkippedBudget,
            retake: false,
            detail: Some("capture deadline expired".into()),
        })
        .collect();
        return failed_window_capture_outcome(
            window_id,
            false,
            started,
            clock(),
            attempts,
            Vec::new(),
        );
    }

    let run_skylight_solo = |clock: &mut C,
                             wait_until: &mut W,
                             start_skylight: S,
                             mut attempts: Vec<CaptureAttempt>,
                             mut errors: Vec<String>|
     -> WindowCaptureOutcome {
        let now = clock();
        if remaining_budget_at(deadline, now).is_none() {
            attempts.push(CaptureAttempt {
                backend: CaptureBackend::Skylight,
                ms: 0,
                outcome: CaptureAttemptOutcome::SkippedBudget,
                retake: false,
                detail: Some("capture deadline expired".into()),
            });
            return failed_window_capture_outcome(
                window_id,
                false,
                started,
                clock(),
                attempts,
                errors,
            );
        }
        let sky_started = now;
        let mut sky_flight = match start_skylight(window_id, deadline) {
            Ok(flight) => flight,
            Err(err) => {
                let (attempt, message) = record_backend_failure(
                    CaptureBackend::Skylight,
                    elapsed_ms_at(sky_started, clock()),
                    Err(err),
                );
                attempts.push(attempt);
                errors.push(message);
                return failed_window_capture_outcome(
                    window_id,
                    false,
                    started,
                    clock(),
                    attempts,
                    errors,
                );
            }
        };
        let response = loop {
            match wait_until(deadline) {
                RaceWait::Event(RaceEvent::Skylight(res)) => {
                    sky_flight.complete();
                    break Some(res);
                }
                RaceWait::Event(RaceEvent::Sck(_) | RaceEvent::SckRetry(_)) => continue,
                RaceWait::Timeout => break None,
            }
        };
        let ms = elapsed_ms_at(sky_started, clock());
        match response {
            Some(Ok(captured)) if !captured.image.is_empty() => {
                attempts.push(CaptureAttempt {
                    backend: CaptureBackend::Skylight,
                    ms,
                    outcome: CaptureAttemptOutcome::Ok,
                    retake: false,
                    detail: None,
                });
                WindowCaptureOutcome {
                    result: Ok(captured.image),
                    native_size: captured.native_size,
                    backend: Some(CaptureBackend::Skylight),
                    verified_window: captured.verified_window,
                    timed_out: false,
                    elapsed_ms: elapsed_ms_at(started, clock()),
                    attempts,
                }
            }
            Some(Ok(_)) => {
                let (attempt, message) =
                    record_backend_failure(CaptureBackend::Skylight, ms, Ok(()));
                attempts.push(attempt);
                errors.push(message);
                failed_window_capture_outcome(window_id, false, started, clock(), attempts, errors)
            }
            Some(Err(err)) => {
                let (attempt, message) =
                    record_backend_failure(CaptureBackend::Skylight, ms, Err(err));
                attempts.push(attempt);
                errors.push(message);
                failed_window_capture_outcome(window_id, false, started, clock(), attempts, errors)
            }
            None => {
                sky_flight.expire();
                let (attempt, message) = record_backend_failure(
                    CaptureBackend::Skylight,
                    ms,
                    Err(BackendAttemptError {
                        outcome: CaptureAttemptOutcome::Timeout,
                        error: anyhow::anyhow!("SkyLight capture timed out after {ms} ms"),
                    }),
                );
                attempts.push(attempt);
                errors.push(message);
                failed_window_capture_outcome(window_id, false, started, clock(), attempts, errors)
            }
        }
    };

    let run_shell_then_skylight = |clock: &mut C,
                                   wait_until: &mut W,
                                   run_shell: F,
                                   start_skylight: S,
                                   sck_outcome: CaptureAttemptOutcome,
                                   mut attempts: Vec<CaptureAttempt>,
                                   mut errors: Vec<String>|
     -> WindowCaptureOutcome {
        let now = clock();
        if let Some(remaining) = remaining_budget_at(deadline, now) {
            if let Some((skip_outcome, reason)) =
                should_skip_screencapture_fallback(Some(sck_outcome), remaining, true)
            {
                let (attempt, message) =
                    skipped_screencapture_attempt(shell_disabled, skip_outcome, reason);
                attempts.push(attempt);
                errors.push(message);
            } else {
                let shell_deadline = backend_deadline(
                    CaptureBackend::Screencapture,
                    now,
                    remaining,
                    &[CaptureBackend::Skylight],
                    shell_disabled,
                );
                let shell_started = now;
                let response = run_shell(window_id, shell_deadline);
                let ms = elapsed_ms_at(shell_started, clock());
                match response {
                    Ok(image) if !image.is_empty() => {
                        attempts.push(CaptureAttempt {
                            backend: CaptureBackend::Screencapture,
                            ms,
                            outcome: CaptureAttemptOutcome::Ok,
                            retake: false,
                            detail: None,
                        });
                        return WindowCaptureOutcome {
                            result: Ok(image),
                            native_size: None,
                            backend: Some(CaptureBackend::Screencapture),
                            verified_window: None,
                            timed_out: false,
                            elapsed_ms: elapsed_ms_at(started, clock()),
                            attempts,
                        };
                    }
                    Ok(_) => {
                        let (attempt, message) =
                            record_backend_failure(CaptureBackend::Screencapture, ms, Ok(()));
                        attempts.push(attempt);
                        errors.push(message);
                    }
                    Err(err) => {
                        let (attempt, message) =
                            record_backend_failure(CaptureBackend::Screencapture, ms, Err(err));
                        attempts.push(attempt);
                        errors.push(message);
                    }
                }
            }
        } else {
            attempts.push(CaptureAttempt {
                backend: CaptureBackend::Screencapture,
                ms: 0,
                outcome: CaptureAttemptOutcome::SkippedBudget,
                retake: false,
                detail: Some("capture deadline expired".into()),
            });
        }
        run_skylight_solo(clock, wait_until, start_skylight, attempts, errors)
    };

    let sck_started = started;
    let mut retried_after_abort = false;
    let mut sck_flight;
    'sck: loop {
        sck_flight = match start_sck(window_id, deadline) {
            Ok(flight) => Some(flight),
            Err(err) => {
                let outcome = err.outcome;
                let now = clock();
                let (attempt, message) = record_backend_failure(
                    CaptureBackend::Screencapturekit,
                    elapsed_ms_at(sck_started, now),
                    Err(err),
                );
                if matches!(
                    outcome,
                    CaptureAttemptOutcome::Timeout | CaptureAttemptOutcome::Stalled
                ) {
                    return sck_timeout_or_stall_outcome(
                        window_id,
                        shell_disabled,
                        started,
                        now,
                        attempt,
                        message,
                    );
                }
                return run_shell_then_skylight(
                    &mut clock,
                    &mut wait_until,
                    run_shell,
                    start_skylight,
                    outcome,
                    vec![attempt],
                    vec![message],
                );
            }
        };

        // Wait exclusively on ScreenCaptureKit until `deadline` while it is active.
        loop {
            match wait_until(deadline) {
                RaceWait::Event(RaceEvent::SckRetry(err)) => {
                    if let Some(mut flight) = sck_flight.take() {
                        flight.complete();
                    }
                    let now = clock();
                    if !retried_after_abort && remaining_budget_at(deadline, now).is_some() {
                        retried_after_abort = true;
                        continue 'sck;
                    }
                    let outcome = err.outcome;
                    let ms = elapsed_ms_at(sck_started, now);
                    let (attempt, message) =
                        record_backend_failure(CaptureBackend::Screencapturekit, ms, Err(err));
                    if matches!(
                        outcome,
                        CaptureAttemptOutcome::Timeout | CaptureAttemptOutcome::Stalled
                    ) {
                        return sck_timeout_or_stall_outcome(
                            window_id,
                            shell_disabled,
                            started,
                            now,
                            attempt,
                            message,
                        );
                    }
                    return run_shell_then_skylight(
                        &mut clock,
                        &mut wait_until,
                        run_shell,
                        start_skylight,
                        outcome,
                        vec![attempt],
                        vec![message],
                    );
                }
                RaceWait::Event(RaceEvent::Sck(res)) => {
                    if let Some(mut flight) = sck_flight.take() {
                        flight.complete();
                    }
                    let now = clock();
                    let ms = elapsed_ms_at(sck_started, now);
                    match res {
                        Ok(captured) if !captured.image.is_empty() => {
                            let captured = Arc::try_unwrap(captured)
                                .unwrap_or_else(|shared| (*shared).clone());
                            return WindowCaptureOutcome {
                                result: Ok(captured.image),
                                native_size: captured.native_size,
                                backend: Some(CaptureBackend::Screencapturekit),
                                verified_window: captured.verified_window,
                                timed_out: false,
                                elapsed_ms: elapsed_ms_at(started, now),
                                attempts: vec![CaptureAttempt {
                                    backend: CaptureBackend::Screencapturekit,
                                    ms,
                                    outcome: CaptureAttemptOutcome::Ok,
                                    retake: false,
                                    detail: None,
                                }],
                            };
                        }
                        Ok(_) => {
                            let (attempt, message) = record_backend_failure(
                                CaptureBackend::Screencapturekit,
                                ms,
                                Ok(()),
                            );
                            return run_shell_then_skylight(
                                &mut clock,
                                &mut wait_until,
                                run_shell,
                                start_skylight,
                                CaptureAttemptOutcome::Empty,
                                vec![attempt],
                                vec![message],
                            );
                        }
                        Err(err) => {
                            let outcome = err.outcome;
                            let (attempt, message) = record_backend_failure(
                                CaptureBackend::Screencapturekit,
                                ms,
                                Err(err),
                            );
                            if matches!(
                                outcome,
                                CaptureAttemptOutcome::Timeout | CaptureAttemptOutcome::Stalled
                            ) {
                                return sck_timeout_or_stall_outcome(
                                    window_id,
                                    shell_disabled,
                                    started,
                                    now,
                                    attempt,
                                    message,
                                );
                            }
                            return run_shell_then_skylight(
                                &mut clock,
                                &mut wait_until,
                                run_shell,
                                start_skylight,
                                outcome,
                                vec![attempt],
                                vec![message],
                            );
                        }
                    }
                }
                RaceWait::Event(RaceEvent::Skylight(_)) => continue,
                RaceWait::Timeout => break 'sck,
            }
        }
    }

    let timeout_now = clock();
    if let Some(flight) = sck_flight.take() {
        flight.expire();
    }
    let sck_ms = elapsed_ms_at(sck_started, timeout_now);
    let (sck_attempt, sck_error) = record_backend_failure(
        CaptureBackend::Screencapturekit,
        sck_ms,
        Err(BackendAttemptError {
            outcome: CaptureAttemptOutcome::Timeout,
            error: anyhow::anyhow!("ScreenCaptureKit capture timed out after {sck_ms} ms"),
        }),
    );
    failed_window_capture_outcome(
        window_id,
        false,
        started,
        clock(),
        vec![
            sck_attempt,
            CaptureAttempt {
                backend: CaptureBackend::Screencapture,
                ms: 0,
                outcome: CaptureAttemptOutcome::SkippedBudget,
                retake: false,
                detail: Some("capture deadline expired".into()),
            },
            CaptureAttempt {
                backend: CaptureBackend::Skylight,
                ms: 0,
                outcome: CaptureAttemptOutcome::SkippedBudget,
                retake: false,
                detail: Some("capture deadline expired".into()),
            },
        ],
        vec![sck_error],
    )
}

/// Capture a window within a single monotonic `deadline` covering direct-
/// capture consent, ScreenCaptureKit, `screencapture`, and SkyLight.
///
/// Callers pass `off_space` and any `preflight` `WindowDescription` from their
/// preflight lookup so Space-membership IPC runs outside `deadline` and
/// ScreenCaptureKit avoids a redundant pre-capture `describe_window` lookup.
///
/// `max_dim` (`0`: native size) is the long-edge cap the caller will encode
/// with. ScreenCaptureKit may apply it on the GPU and then reports
/// `native_size`; the fallbacks return native frames for the encoder to resize.
pub(crate) fn screenshot_window_image_within(
    window_id: u32,
    deadline: Instant,
    off_space: bool,
    preflight: Option<crate::windows::WindowDescription>,
    max_dim: u32,
) -> WindowCaptureOutcome {
    let started = Instant::now();
    let consent_timeout = remaining_budget(deadline).unwrap_or(Duration::ZERO);
    if let Some(reason) = crate::capture_consent::capture_blocked_reason_within(consent_timeout) {
        invalidate_capture_caches();
        let timed_out = reason.starts_with(crate::capture_consent::CONSENT_UNREADABLE_CODE);
        let ms = elapsed_ms(started);
        return WindowCaptureOutcome {
            result: Err(anyhow::anyhow!("{reason}")),
            native_size: None,
            backend: None,
            verified_window: None,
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
    let shell_disabled = screencapture_disabled();
    let skylight_bounds = skylight_validation_bounds(off_space, preflight.as_ref());
    let mut outcome = if off_space {
        let mut preflight = preflight;
        capture_window_with_budget_for_shell(
            window_id,
            true,
            shell_disabled,
            deadline,
            move |wid, attempt_deadline| {
                screenshot_window_bytes_sck_within(wid, preflight.take(), max_dim, attempt_deadline)
            },
            screenshot_window_bytes_shell_within,
            move |wid, attempt_deadline| {
                screenshot_window_bytes_skylight_within(
                    wid,
                    skylight_bounds.clone(),
                    attempt_deadline,
                )
            },
        )
    } else {
        capture_on_space(window_id, shell_disabled, preflight, max_dim, deadline)
    };
    outcome.elapsed_ms = elapsed_ms(started);
    outcome
}

/// Route a sequential window capture by Space under one monotonic `deadline`.
///
/// Used directly for off-Space windows (SkyLight first, then the public chain).
/// When another enabled fallback remains, each backend gets a capped share of
/// the remaining budget via [`backend_deadline`] so a slow backend cannot
/// starve later fallbacks; `/usr/sbin/screencapture` is skipped after a
/// ScreenCaptureKit timeout or stall refusal (not healthy concurrent `Busy`).
/// Once `deadline` expires,
/// remaining backends are skipped without starting.
#[cfg(test)]
fn capture_window_with_budget<N, F, S>(
    window_id: u32,
    off_space: bool,
    deadline: Instant,
    mut sck: N,
    shell: F,
    skylight: S,
) -> WindowCaptureOutcome
where
    N: FnMut(u32, Instant) -> Result<CapturedImage, BackendAttemptError>,
    F: FnMut(u32, Instant) -> Result<CapturedImage, BackendAttemptError>,
    S: FnMut(u32, Instant) -> Result<CapturedImage, BackendAttemptError>,
{
    capture_window_with_budget_for_shell(
        window_id,
        off_space,
        false,
        deadline,
        move |wid, attempt_deadline| sck(wid, attempt_deadline).map(CapturedWindow::unverified),
        shell,
        skylight,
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
    N: FnMut(u32, Instant) -> Result<CapturedWindow, BackendAttemptError>,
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
    N: FnMut(u32, Instant) -> Result<CapturedWindow, BackendAttemptError>,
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
    let mut sck_outcome = None;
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
        if backend == CaptureBackend::Screencapture {
            let has_following = !order[index + 1..].is_empty();
            if let Some((skip_outcome, reason)) =
                should_skip_screencapture_fallback(sck_outcome, remaining, has_following)
            {
                let (attempt, message) =
                    skipped_screencapture_attempt(shell_disabled, skip_outcome, reason);
                attempts.push(attempt);
                errors.push(message);
                continue;
            }
        }
        let attempt_deadline =
            backend_deadline(backend, now, remaining, &order[index + 1..], shell_disabled);
        let attempt_started = now;
        let response = match backend {
            CaptureBackend::Screencapturekit => sck(window_id, attempt_deadline),
            CaptureBackend::Screencapture => {
                shell(window_id, attempt_deadline).map(CapturedWindow::unverified)
            }
            CaptureBackend::Skylight => {
                skylight(window_id, attempt_deadline).map(CapturedWindow::unverified)
            }
            CaptureBackend::Consent => unreachable!("consent runs before backend routing"),
        };
        let ms = elapsed_ms_at(attempt_started, clock());
        match response {
            Ok(captured) if !captured.image.is_empty() => {
                attempts.push(CaptureAttempt {
                    backend,
                    ms,
                    outcome: CaptureAttemptOutcome::Ok,
                    retake: false,
                    detail: None,
                });
                return WindowCaptureOutcome {
                    result: Ok(captured.image),
                    native_size: captured.native_size,
                    backend: Some(backend),
                    verified_window: captured.verified_window,
                    timed_out: false,
                    elapsed_ms: elapsed_ms_at(started, clock()),
                    attempts,
                };
            }
            Ok(_) => {
                let (attempt, message) = record_backend_failure(backend, ms, Ok(()));
                if backend == CaptureBackend::Screencapturekit {
                    sck_outcome = Some(attempt.outcome);
                }
                attempts.push(attempt);
                errors.push(message);
            }
            Err(err) => {
                if backend == CaptureBackend::Screencapturekit {
                    sck_outcome = Some(err.outcome);
                }
                let (attempt, message) = record_backend_failure(backend, ms, Err(err));
                attempts.push(attempt);
                errors.push(message);
            }
        }
    }

    failed_window_capture_outcome(window_id, off_space, started, clock(), attempts, errors)
}

/// Off-Space capture through `SLSHWCaptureWindowList`, bounded on its own
/// single-slot worker so a blocked WindowServer call returns at `deadline` and
/// holds at most one thread. Transient timeouts leave `WINDOW_PLAN_CACHE`
/// intact.
fn screenshot_window_bytes_skylight_within(
    window_id: u32,
    expected_bounds: Option<crate::windows::WindowBounds>,
    deadline: Instant,
) -> Result<CapturedImage, BackendAttemptError> {
    let timeout = remaining_budget(deadline).unwrap_or(Duration::ZERO);
    run_bounded_worker(
        &SKYLIGHT_CAPTURE_GATE,
        "cua-skylight-window-capture",
        "SkyLight",
        timeout,
        move || screenshot_window_bytes_skylight_for_bounds(window_id, expected_bounds.as_ref()),
    )
    .map_err(map_skylight_worker_error)
}

/// Return preflight bounds for SkyLight dimension validation only on the
/// off-Space path, where ScreenCaptureKit and `screencapture` follow. On-Space
/// SkyLight is terminal, so returning `None` defers validation to live bounds
/// in `verified_capture` / `px_frame::resolve_frame_for_info_with` (preserving
/// one-shot retake, `px_frame_mismatch`, and cache invalidation without
/// rejecting resized windows against `CachedPreflight::Stale` bounds).
fn skylight_validation_bounds(
    off_space: bool,
    preflight: Option<&crate::windows::WindowDescription>,
) -> Option<crate::windows::WindowBounds> {
    if off_space {
        preflight.map(|window| window.bounds.clone())
    } else {
        None
    }
}

/// Reject an off-Space SkyLight backing-store frame whose dimensions are
/// clipped or incoherent against known preflight bounds (for example, an
/// overhanging window clipped to the display edge), so fallback backends run
/// instead of surfacing a clipped frame.
fn validate_skylight_frame_bounds(
    window_id: u32,
    expected_bounds: Option<&crate::windows::WindowBounds>,
    width: u32,
    height: u32,
) -> anyhow::Result<()> {
    let Some(bounds) = expected_bounds.filter(|b| b.width > 0.0 && b.height > 0.0) else {
        return Ok(());
    };
    crate::tools::px_frame::validate_capture_frame(window_id, bounds, width, height)
        .map(|_| ())
        .map_err(|err| {
            anyhow::anyhow!(
                "SLSHWCaptureWindowList returned a display-clipped or incoherent frame: {err:?}"
            )
        })
}

/// Validate `CGImage` dimensions against `expected_bounds` before running full
/// RGBA readback so clipped frames skip allocation, copy, and unpremultiply.
fn decode_skylight_image_for_bounds(
    window_id: u32,
    expected_bounds: Option<&crate::windows::WindowBounds>,
    image: &core_graphics::image::CGImage,
    to_rgba: impl FnOnce(&core_graphics::image::CGImage, &str) -> anyhow::Result<RgbaFrame>,
) -> anyhow::Result<CapturedImage> {
    let width = checked_image_dim(image.width(), "CGImage width")?;
    let height = checked_image_dim(image.height(), "CGImage height")?;
    validate_skylight_frame_bounds(window_id, expected_bounds, width, height)?;
    to_rgba(image, &format!("window {window_id}")).map(CapturedImage::Rgba)
}

/// Capture through `SLSHWCaptureWindowList` (see module docs), validating
/// pixel dimensions against `expected_bounds` before RGBA readback when known.
fn screenshot_window_bytes_skylight_for_bounds(
    window_id: u32,
    expected_bounds: Option<&crate::windows::WindowBounds>,
) -> anyhow::Result<CapturedImage> {
    let image = crate::input::skylight::hw_capture_window(window_id).ok_or_else(|| {
        anyhow::anyhow!("SLSHWCaptureWindowList returned no image for window {window_id}")
    })?;
    decode_skylight_image_for_bounds(window_id, expected_bounds, &image, core_cgimage_to_rgba)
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

pub(crate) fn screenshot_display_image() -> anyhow::Result<CapturedImage> {
    Ok(capture_main_display(0)?.image)
}

/// Main-display pixels, possibly scaled down by ScreenCaptureKit, with the
/// size of the display before that.
pub struct CapturedDisplay {
    pub image: CapturedImage,
    pub native_size: (u32, u32),
}

impl CapturedDisplay {
    /// A capture nothing has scaled.
    fn native(image: CapturedImage) -> anyhow::Result<Self> {
        let native_size = image.dimensions()?;
        Ok(Self { image, native_size })
    }
}

/// The main display with every window on it. `screencapture` cannot scale, so
/// its image stays native and the encoder applies the cap.
fn capture_main_display(max_dim: u32) -> anyhow::Result<CapturedDisplay> {
    refuse_without_direct_capture_consent()?;
    display_capture_with(
        screencapture_disabled(),
        || CapturedDisplay::native(CapturedImage::Png(screenshot_display_bytes_tool()?)),
        || run_main_display_sck_worker(None, max_dim),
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

static DISPLAY_CAPTURE_GATE: LazyLock<Arc<SingleFlight>> = LazyLock::new(open_gate);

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

fn run_main_display_sck_worker(
    excluded_window_id: Option<u32>,
    max_dim: u32,
) -> anyhow::Result<CapturedDisplay> {
    let deadline = Instant::now() + DISPLAY_CAPTURE_NATIVE_TIMEOUT;
    let result = finish_bounded_worker_with(
        run_bounded_worker(
            &DISPLAY_CAPTURE_GATE,
            "cua-sck-window-capture",
            "ScreenCaptureKit",
            DISPLAY_CAPTURE_NATIVE_TIMEOUT,
            move || screenshot_main_display_sck(excluded_window_id, deadline, max_dim),
        ),
        invalidate_main_display_cache,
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
            Some(window_id) if cursor_overlay::OVERLAY.may_show_pixels() => {
                ExclusionStart::Excluded {
                    method: OVERLAY_EXCLUSION_METHOD,
                    hidden: window_id,
                }
            }
            // No overlay window, or nothing painted in it: the plain display
            // capture has no overlay pixels to leave out.
            _ => ExclusionStart::NotPresent { hold: None },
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
    let (display, overlay) = screenshot_display_image_excluding_overlay(0)?;
    Ok((display.image.into_png()?, overlay))
}

/// Capture the main display for the agent with the Driver's cursor overlay
/// window left out, keeping raw RGBA pixels when ScreenCaptureKit succeeds so
/// callers can resize and encode once via [`CapturedImage::encode`].
///
/// ScreenCaptureKit scales the frame down to `max_dim` (`0`: native size) on
/// the GPU, to the size the encoder would resize to. A fallback frame stays
/// native. Either way `native_size` is the size of the display.
///
/// `screencapture` cannot leave a window out and costs a process and a file,
/// so it is only the fallback when ScreenCaptureKit fails.
pub fn screenshot_display_image_excluding_overlay(
    max_dim: u32,
) -> anyhow::Result<(
    CapturedDisplay,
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
            return match run_main_display_sck_worker(None, max_dim) {
                Ok(image) => Ok((image, ResidualCheck::Clean)),
                // With `screencapture` off the fallback is this same capture.
                Err(error) if screencapture_disabled() => Err(error),
                Err(error) => {
                    tracing::warn!("ScreenCaptureKit display capture failed: {error:#}");
                    Ok((capture_main_display(max_dim)?, ResidualCheck::Clean))
                }
            };
        };
        match run_main_display_sck_worker(Some(overlay_window_id), max_dim) {
            Ok(image) => Ok((image, ResidualCheck::Clean)),
            Err(error) => {
                tracing::warn!(
                    "ScreenCaptureKit display capture without the overlay failed: {error:#}"
                );
                let image = capture_main_display(max_dim)?;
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

/// Output configuration for a main-display capture of `native_size`, scaled
/// down to `max_dim` (`0`: native size) on the GPU.
///
/// The output size is the one [`CapturedImage::encode`] would resize to, and
/// the display is stretched over all of it, so a pixel maps back to the screen
/// exactly as after that resize, with no letterbox from the rounded aspect
/// ratio. `screencapture -x` leaves the hardware pointer out too.
fn display_capture_config(
    native_size: (u32, u32),
    max_dim: u32,
) -> screencapturekit::prelude::SCStreamConfiguration {
    let size = capped_dimensions(native_size.0, native_size.1, max_dim);
    let config = window_capture_config(size.0, size.1);
    if size == native_size {
        config
    } else {
        config.with_preserves_aspect_ratio(false)
    }
}

/// The display size behind a delivered frame. Vouch for `native_size` only
/// when the frame came back at the `requested` size; any other frame was not
/// scaled as planned and is its own reference.
fn display_native_size(
    native_size: (u32, u32),
    requested: (u32, u32),
    delivered: (u32, u32),
) -> (u32, u32) {
    if delivered == requested {
        native_size
    } else {
        delivered
    }
}

fn capture_main_display_with_handle(
    display: &screencapturekit::shareable_content::SCDisplay,
    overlay: Option<&screencapturekit::shareable_content::SCWindow>,
    max_dim: u32,
) -> anyhow::Result<CapturedDisplay> {
    use screencapturekit::prelude::SCContentFilter;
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
    let native_size = (
        rounded_pixel_dim(width_pts * scale, "width")?,
        rounded_pixel_dim(height_pts * scale, "height")?,
    );
    let config = display_capture_config(native_size, max_dim);

    let image = SCScreenshotManager::capture_image(&filter, &config)
        .map_err(|e| anyhow::anyhow!("SCScreenshotManager::capture_image failed: {e}"))?;
    let frame = cgimage_to_rgba(&image, "main display")?;
    let native_size = display_native_size(
        native_size,
        (config.width(), config.height()),
        (frame.width, frame.height),
    );
    Ok(CapturedDisplay {
        image: CapturedImage::Rgba(frame),
        native_size,
    })
}

/// Main display through a ScreenCaptureKit display filter, scaled down to
/// `max_dim` (`0`: native size), with `excluded_window_id` (the overlay) left
/// out. Requires macOS 14 for `SCScreenshotManager`.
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
    max_dim: u32,
) -> anyhow::Result<CapturedDisplay> {
    capture_with_display_cache(
        main_display_cache(),
        excluded_window_id,
        deadline,
        Instant::now,
        current_main_display_identity,
        overlay_window_owned_by_self,
        fetch_main_display_sck,
        |display, overlay| capture_main_display_with_handle(display, overlay, max_dim),
        release_display_handles,
    )
}

/// Skip an implicit capture that would make macOS show its one-time
/// direct-capture consent over the user's window (CUA-1792).
pub(crate) fn refuse_without_direct_capture_consent() -> anyhow::Result<()> {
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

static CAPTURE_WARMUP: CaptureWarmup = CaptureWarmup::new();

/// Cached process-wide ScreenCaptureKit warm-up readiness.
///
/// Never initiates a capture probe; returns `ready: true` only after a real
/// ScreenCaptureKit capture has completed in this process.
pub fn capture_readiness() -> cua_driver_core::health_report::CaptureReadiness {
    CAPTURE_WARMUP.readiness()
}

/// Trigger an asynchronous, non-blocking ScreenCaptureKit warm-up probe on the
/// shared window-capture worker when Screen Recording is granted and direct
/// capture consent is already recorded (so no system prompt is shown).
///
/// Safe to call repeatedly; no-ops while already warming or once ready.
pub fn start_capture_warmup() {
    let blocked = || {
        if !crate::permissions::status::screen_recording_granted() {
            Some("screen_recording_not_granted")
        } else if !crate::capture_consent::direct_capture_consented() {
            Some("direct_capture_consent_not_recorded")
        } else {
            None
        }
    };
    let _ = CAPTURE_WARMUP.start(
        "cua-sck-warmup",
        blocked,
        || match finish_bounded_worker_with(
            run_bounded_worker(
                &WINDOW_CAPTURE_GATE,
                "cua-sck-warmup-probe",
                "ScreenCaptureKit",
                CAPTURE_WARMUP_TIMEOUT,
                || Ok(capture_probe_frame()),
            ),
            invalidate_main_display_cache,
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
    use std::sync::mpsc;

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

            known_scale: Some(scale),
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

            known_scale: Some(2.0),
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

            known_scale: Some(1.0),
            is_mirrored: false,
        };
        let secondary_hi = DisplayCandidate {
            display_id: 2,
            frame: shared_frame,
            scale_bits: scale_to_bits(2.0),

            known_scale: Some(2.0),
            is_mirrored: false,
        };
        let mirror_dest = DisplayCandidate {
            display_id: 1,
            frame: shared_frame,
            scale_bits: scale_to_bits(3.0),

            known_scale: Some(3.0),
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

            known_scale: Some(2.0),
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
        let matched = |image| CaptureIdentityValidation::Matched(CapturedWindow::unverified(image));
        assert!(is_fully_transparent_image(&transparent));
        assert!(!is_fully_transparent_image(&opaque));
        assert!(!matched(transparent.clone()).has_verified_pixels());
        assert!(matched(opaque.clone()).has_verified_pixels());
        assert!(!matched(png(Vec::new())).has_verified_pixels());

        let fallback_calls = Cell::new(0u32);
        let got = capture_with_transparent_fallback(true, matched(transparent.clone()), || {
            fallback_calls.set(fallback_calls.get() + 1);
            Ok(matched(opaque.clone()))
        })
        .expect("fallback succeeds");
        assert_eq!(fallback_calls.get(), 1);
        assert!(matches!(got, CaptureIdentityValidation::Matched(w) if w.image == opaque));

        // Opaque display-cropped frame does not invoke fallback.
        let got_opaque = capture_with_transparent_fallback(true, matched(opaque.clone()), || {
            panic!("opaque crop must not fall back")
        })
        .expect("opaque returned directly");
        assert!(matches!(got_opaque, CaptureIdentityValidation::Matched(w) if w.image == opaque));

        // Already on desktopIndependentWindow: do not recurse on transparent frame.
        let got_non_crop =
            capture_with_transparent_fallback(false, matched(transparent.clone()), || {
                panic!("non-cropped plan must not fall back")
            })
            .expect("non-cropped transparent returned directly");
        assert!(
            matches!(got_non_crop, CaptureIdentityValidation::Matched(w) if w.image == transparent)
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

    /// The GPU downscale must land on the encoder's own output size and cover
    /// it with exactly the window, or clicks aimed from the frame would drift.
    #[test]
    fn downscaled_window_config_matches_the_encoder_size_and_fills_it() {
        use screencapturekit::cg::CGRect;
        let crop = CGRect::new(40.0, 25.0, 151.0, 94.5);
        let native = (302, 189);
        for max_dim in [156, 100, 77] {
            let config = downscaled_window_config(native, Some(crop), max_dim).expect("downscaled");
            let size = (config.width(), config.height());
            let frame = CapturedImage::Rgba(RgbaFrame {
                width: native.0,
                height: native.1,
                rgba: vec![0x5a; native.0 as usize * native.1 as usize * 4],
            });
            let quality = cua_driver_core::image_utils::ScreenshotEncoding::Jpeg { quality: 1 };
            let (_, w, h) = frame.encode(max_dim, quality).expect("encode");
            assert_eq!(size, (w, h), "max_dim {max_dim}");
            // A second cap at the same limit must leave the frame alone.
            assert_eq!(capped_dimensions(size.0, size.1, max_dim), size);
            let rect = config.source_rect();
            assert_eq!(
                (
                    rect.origin.x,
                    rect.origin.y,
                    rect.size.width,
                    rect.size.height
                ),
                (40.0, 25.0, 151.0, 94.5)
            );
            assert!(!config.shows_cursor());
            assert!(!config.preserves_aspect_ratio(), "no letterbox");
        }
    }

    /// The display downscale must land on the encoder's own output size, and
    /// the reported native size must stay the full display's.
    #[test]
    fn display_capture_config_downscales_to_the_encoder_size_and_keeps_the_native_size() {
        for native in [(3024, 1964), (5120, 2880), (2160, 3840), (1920, 1080)] {
            for max_dim in [1366, 1000, 777] {
                let config = display_capture_config(native, max_dim);
                let out = (config.width(), config.height());
                assert_eq!(out, capped_dimensions(native.0, native.1, max_dim));
                assert!(out != native && out.0.max(out.1) <= max_dim);
                // The encoder's cap at the same limit leaves the frame alone.
                assert_eq!(capped_dimensions(out.0, out.1, max_dim), out);
                assert!(!config.shows_cursor());
                assert!(!config.preserves_aspect_ratio(), "no letterbox");
                assert_eq!(display_native_size(native, out, out), native);
            }
            for max_dim in [0, native.0.max(native.1), 8000] {
                let config = display_capture_config(native, max_dim);
                assert_eq!((config.width(), config.height()), native);
                assert!(!config.shows_cursor());
                assert_eq!(display_native_size(native, native, native), native);
            }
        }
        // A frame of another size is never credited with the planned scale.
        assert_eq!(
            display_native_size((3024, 1964), (1366, 887), (1512, 982)),
            (1512, 982)
        );
    }

    #[test]
    fn a_fallback_display_capture_reports_its_own_size_as_native() {
        let png = cua_driver_core::image_utils::encode_rgba_to_png(&[0x5a; 8 * 4 * 4], 8, 4)
            .expect("fixture");
        let display = CapturedDisplay::native(CapturedImage::Png(png)).expect("native");
        assert_eq!(display.native_size, (8, 4));
        assert!(CapturedDisplay::native(CapturedImage::Png(b"not-a-png".to_vec())).is_err());
    }

    /// Checks on a live display that the GPU downscale covers the same area as
    /// the native capture: shifting it by one pixel must match worse.
    #[test]
    #[ignore = "needs a desktop session and the Screen Recording grant"]
    fn gpu_downscaled_display_lines_up_with_the_native_capture() {
        const MAX_DIM: u32 = 1000;
        let capture = |max_dim| {
            let started = Instant::now();
            let display = run_main_display_sck_worker(None, max_dim).expect("display capture");
            eprintln!("max_dim {max_dim}: captured in {:?}", started.elapsed());
            display
        };
        capture(0); // Warm the handle cache.
        let native = capture(0);
        let scaled = capture(MAX_DIM);
        assert_eq!(native.image.dimensions().unwrap(), native.native_size);
        assert_eq!(scaled.native_size, native.native_size);
        let CapturedImage::Rgba(gpu) = scaled.image else {
            panic!("ScreenCaptureKit returns raw pixels");
        };
        let encoding = cua_driver_core::image_utils::ScreenshotEncoding::Png;
        let (png, w, h) = native.image.encode(MAX_DIM, encoding).expect("encode");
        assert_eq!((w, h), (gpu.width, gpu.height));
        let cpu = image::load_from_memory(&png).expect("decode").into_rgba8();
        let difference = |dx: i64, dy: i64| -> u64 {
            let (w, h) = (i64::from(w), i64::from(h));
            let mut total = 0;
            for y in 1..h - 1 {
                for x in 1..w - 1 {
                    let at = (((y + dy) * w + x + dx) * 4) as usize;
                    let want = cpu.get_pixel(x as u32, y as u32).0;
                    total += (0..3)
                        .map(|c| u64::from(gpu.rgba[at + c].abs_diff(want[c])))
                        .sum::<u64>();
                }
            }
            total
        };
        let aligned = difference(0, 0);
        for (dx, dy) in [(1, 0), (-1, 0), (0, 1), (0, -1)] {
            let shifted = difference(dx, dy);
            eprintln!("shift ({dx}, {dy}): {shifted} against {aligned} aligned");
            assert!(aligned <= shifted, "drifted by ({dx}, {dy})");
        }
    }

    #[test]
    fn windows_that_fit_or_have_no_exact_source_rect_are_captured_natively() {
        use screencapturekit::cg::CGRect;
        let crop = Some(CGRect::new(0.0, 0.0, 700.0, 500.0));
        assert!(downscaled_window_config((1400, 1000), crop, 0).is_none());
        assert!(downscaled_window_config((1400, 1000), crop, 1400).is_none());
        assert!(downscaled_window_config((1400, 1000), crop, 1568).is_none());
        assert!(downscaled_window_config((1400, 1000), None, 800).is_none());
    }

    #[test]
    fn native_dimensions_prefer_the_size_before_the_gpu_downscale() {
        let image = CapturedImage::Rgba(RgbaFrame {
            width: 2,
            height: 1,
            rgba: vec![255; 8],
        });
        assert_eq!(native_dimensions(&image, None).unwrap(), (2, 1));
        assert_eq!(native_dimensions(&image, Some((4, 2))).unwrap(), (4, 2));
        assert!(native_dimensions(&png(vec![1, 2, 3]), None).is_err());
    }

    /// Captures every window that ScreenCaptureKit can downscale both ways and
    /// checks the two images line up: a shift of the GPU image by even one
    /// pixel must match the resized native image worse than no shift.
    #[test]
    #[ignore = "needs a desktop session and the Screen Recording grant"]
    fn gpu_downscale_lines_up_with_the_native_capture() {
        const MAX_DIM: u32 = 700;
        let capture = |id, max_dim| {
            let deadline = Instant::now() + DEFAULT_WINDOW_CAPTURE_TIMEOUT;
            screenshot_window_image_within(id, deadline, false, None, max_dim)
        };
        let mut compared = 0;
        for window in crate::windows::visible_windows_without_spaces() {
            let id = window.window_id;
            let scaled = capture(id, MAX_DIM);
            let Some(native_size) = scaled.native_size else {
                eprintln!("window {id}: captured natively");
                continue;
            };
            let CapturedImage::Rgba(gpu) = scaled.result.expect("scaled capture") else {
                panic!("a downscaled frame holds raw pixels");
            };
            let native = capture(id, 0);
            assert_eq!(native.native_size, None);
            let native = native.result.expect("native capture");
            if native.dimensions().expect("dimensions") != native_size {
                continue; // Resized in between.
            }
            let encoding = cua_driver_core::image_utils::ScreenshotEncoding::Png;
            let (png, w, h) = native.encode(MAX_DIM, encoding).expect("encode");
            assert_eq!((w, h), (gpu.width, gpu.height), "window {id}");
            let cpu = image::load_from_memory(&png).expect("decode").into_rgba8();
            let difference = |dx: i64, dy: i64| -> f64 {
                let (w, h) = (i64::from(w), i64::from(h));
                let mut total = 0u64;
                for y in 1..h - 1 {
                    for x in 1..w - 1 {
                        let at = (((y + dy) * w + x + dx) * 4) as usize;
                        let want = cpu.get_pixel(x as u32, y as u32).0;
                        total += (0..3)
                            .map(|c| u64::from(gpu.rgba[at + c].abs_diff(want[c])))
                            .sum::<u64>();
                    }
                }
                total as f64 / (w * h) as f64
            };
            let aligned = difference(0, 0);
            eprintln!("window {id}: {native_size:?} -> {w}x{h}, mean difference {aligned:.3}");
            for (dx, dy) in [(1, 0), (-1, 0), (0, 1), (0, -1)] {
                let shifted = difference(dx, dy);
                assert!(aligned <= shifted, "window {id} drifted by ({dx}, {dy})");
            }
            compared += 1;
        }
        assert!(compared > 0, "no window could be compared");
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

        let outcome = capture_then_validate_identity(
            before,
            || Ok(CapturedWindow::unverified(png(vec![1, 2, 3]))),
            || Ok((None, after)),
        )
        .expect("capture and identity read succeed");

        assert!(!outcome.has_verified_pixels());
        assert!(matches!(
            outcome,
            CaptureIdentityValidation::Changed(identity) if identity == after
        ));
    }

    #[test]
    fn pooled_native_worker_returns_work_result_and_error() {
        let gate = open_gate();

        let ok = run_native_capture_worker(&gate, Duration::from_secs(5), || Ok(7u8));
        assert_eq!(ok.expect("work result flows through the pooled worker"), 7);

        let err: anyhow::Result<u8> =
            run_native_capture_worker(&gate, Duration::from_secs(5), || {
                Err(anyhow::anyhow!("boom"))
            });
        assert!(err
            .expect_err("work error flows through")
            .to_string()
            .contains("boom"));
    }

    #[test]
    fn a_blocked_native_worker_times_out_then_refuses_as_stalled() {
        let gate = open_gate();
        let (release, blocked) = mpsc::channel::<()>();
        let first = run_bounded_worker(
            &gate,
            "test-skylight-worker",
            "SkyLight",
            Duration::from_millis(50),
            move || {
                let _ = blocked.recv();
                Ok(1u8)
            },
        );
        assert!(
            matches!(&first, Err(NativeWorkerError::TimedOut(message)) if message == "SkyLight capture timed out after 50 ms"),
            "{first:?}"
        );
        let second = run_native_capture_worker(&gate, Duration::from_secs(1), || {
            unreachable!("a refused worker must not start") as anyhow::Result<u8>
        });
        assert!(second
            .unwrap_err()
            .to_string()
            .contains("timed-out ScreenCaptureKit worker is still blocked"));
        release.send(()).expect("release the original worker");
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
    fn sck_timeout_skips_shell_and_leaves_budget_for_skylight_fallback() {
        let shell_calls = Cell::new(0u32);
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
            |_, _| {
                shell_calls.set(shell_calls.get() + 1);
                Err(backend_err(
                    "screencapture must be skipped after SCK timeout",
                ))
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
        assert_eq!(shell_calls.get(), 0);
        assert!(
            sky_remaining_ms.get() > 0,
            "SkyLight must receive positive remaining budget after SCK times out"
        );
        assert_eq!(outcome.attempts.len(), 3);
        assert_eq!(outcome.attempts[0].outcome, CaptureAttemptOutcome::Timeout);
        assert_eq!(
            outcome.attempts[1].outcome,
            CaptureAttemptOutcome::SkippedBudget
        );
        assert_eq!(outcome.attempts[2].outcome, CaptureAttemptOutcome::Ok);
        assert!(
            clock.get() < outer_deadline,
            "bounded fallback chain overran: {:?} >= {:?}",
            clock.get().saturating_duration_since(started),
            outer_deadline.duration_since(started),
        );
    }

    #[test]
    fn sck_fast_error_and_shell_timeout_still_leave_budget_for_skylight_fallback() {
        let sky_remaining_ms = Cell::new(0u128);
        let started = Instant::now();
        let clock = Cell::new(started);
        let outer_deadline = started + Duration::from_millis(2_500);

        let outcome = capture_window_with_clock(
            12,
            false,
            false,
            outer_deadline,
            || clock.get(),
            |_, _| {
                clock.set(clock.get() + Duration::from_millis(20));
                Err(backend_err("unsupported filter"))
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

        assert_eq!(outcome.result.unwrap(), png(b"sky-12".to_vec()));
        assert_eq!(outcome.backend, Some(CaptureBackend::Skylight));
        assert!(!outcome.timed_out);
        assert_eq!(sky_remaining_ms.get(), 1_000);
        assert_eq!(outcome.attempts[0].outcome, CaptureAttemptOutcome::Error);
        assert_eq!(outcome.attempts[1].outcome, CaptureAttemptOutcome::Timeout);
        assert_eq!(outcome.attempts[2].outcome, CaptureAttemptOutcome::Ok);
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
    fn window_plan_cache_ttl_is_sixty_seconds() {
        assert_eq!(WINDOW_PLAN_CACHE_TTL, Duration::from_secs(60));
        let t0 = Instant::now();
        let mut cache = TimedCache::new(WINDOW_PLAN_CACHE_TTL, WINDOW_PLAN_CACHE_CAPACITY);
        cache.insert_at(7u32, "plan", t0);
        assert_eq!(
            cache.get_cloned_at(&7, t0 + Duration::from_secs(30)),
            Some("plan")
        );
        assert_eq!(
            cache.get_cloned_at(&7, t0 + Duration::from_millis(59_999)),
            Some("plan")
        );
        assert_eq!(cache.get_cloned_at(&7, t0 + Duration::from_secs(60)), None);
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
        // Display-worker timeout invalidates only the main-display cache when
        // passed the display-only callback, leaving window plans intact.
        let clear_display_only = || {
            clear_main_display_cache(&display_cache, |handles| {
                display_releases.set(display_releases.get() + 1);
                drop(handles);
            });
        };
        assert!(matches!(
            finish_bounded_worker_with::<u8, _>(
                Err(NativeWorkerError::TimedOut("timed out".into())),
                clear_display_only,
            ),
            Err(NativeWorkerError::TimedOut(_))
        ));
        assert!(display_cache.lock().unwrap().is_empty());
        assert_eq!(plan_cache.lock().unwrap().len(), 2);
        assert_eq!((display_releases.get(), plan_releases.get()), (3, 2));
    }

    fn test_window_description(window_id: u32) -> crate::windows::WindowDescription {
        crate::windows::WindowDescription {
            window_id,
            pid: 42,
            app_name: "Demo".into(),
            title: "Main".into(),
            bounds: crate::windows::WindowBounds {
                x: 0.0,
                y: 0.0,
                width: 800.0,
                height: 600.0,
            },
            layer: 0,
            is_on_screen: true,
            alpha: 1.0,
        }
    }

    fn test_window_identity(is_on_screen: bool, layer: i32, width: f64) -> WindowCaptureIdentity {
        WindowCaptureIdentity::new(
            WindowCaptureMode::Snapshot,
            42,
            layer,
            is_on_screen,
            screencapturekit::cg::CGRect::new(0.0, 0.0, width, 600.0),
            WindowDisplayBinding {
                display_id: Some(1),
                display_frame: Some(RectBits::from_cg_rect(screencapturekit::cg::CGRect::new(
                    0.0, 0.0, 1920.0, 1080.0,
                ))),
                point_pixel_scale: scale_to_bits(2.0),
            },
        )
    }

    fn spawn_blocked_flight(
        gate: &Arc<SingleFlight>,
        name: &str,
    ) -> (SingleFlightFlight, mpsc::Sender<()>, mpsc::Receiver<bool>) {
        let (tx, _rx) = mpsc::channel::<()>();
        let (release, blocked) = mpsc::channel::<()>();
        let (flag_tx, flag_rx) = mpsc::channel::<bool>();
        let flight = gate
            .spawn(
                name,
                tx,
                |_| (),
                move |timed_out| {
                    let _ = blocked.recv();
                    let _ = flag_tx.send(timed_out.load(Ordering::Acquire));
                },
            )
            .expect("spawn blocked flight");
        (flight, release, flag_rx)
    }

    fn wait_until_gate_open(gate: &SingleFlight) {
        let end = Instant::now() + Duration::from_secs(5);
        while gate.is_in_flight() && Instant::now() < end {
            std::thread::yield_now();
        }
        assert!(!gate.is_in_flight(), "gate did not reopen");
    }

    #[test]
    fn sck_past_half_budget_waits_without_launching_skylight_or_screencapture() {
        let t0 = Instant::now();
        let clock = Cell::new(t0);
        let deadline = t0 + Duration::from_millis(5_000);
        let sck_gate = open_gate();
        let (sck_release_slot, sck_flag_slot) = (Cell::new(None), Cell::new(None));
        let shell_calls = Cell::new(0u32);
        let sky_calls = Cell::new(0u32);
        let verified = test_window_description(77);

        let outcome = capture_on_space_with(
            77,
            false,
            deadline,
            || clock.get(),
            |until| {
                assert_eq!(
                    until, deadline,
                    "on-Space capture must wait for ScreenCaptureKit until the full deadline"
                );
                // SCK finishes at 3,800 ms (past 50% of the 5,000 ms budget).
                clock.set(t0 + Duration::from_millis(3_800));
                RaceWait::Event(RaceEvent::Sck(Ok(Arc::new(CapturedWindow {
                    image: png(b"sck-late".to_vec()),
                    native_size: Some((3024, 1964)),
                    verified_window: Some(verified.clone()),
                }))))
            },
            |wid, full_deadline| {
                assert_eq!(wid, 77);
                assert_eq!(full_deadline, deadline, "SCK must keep the full deadline");
                let (flight, release, flag_rx) = spawn_blocked_flight(&sck_gate, "test-sck");
                sck_release_slot.set(Some(release));
                sck_flag_slot.set(Some(flag_rx));
                Ok(SckFlight::Gate(flight))
            },
            |_, _| {
                shell_calls.set(shell_calls.get() + 1);
                Err(backend_err(
                    "screencapture must not run while SCK is active",
                ))
            },
            |_, _| {
                sky_calls.set(sky_calls.get() + 1);
                Err(backend_err("skylight must not hedge while SCK is active"))
            },
        );

        assert_eq!(outcome.result.unwrap(), png(b"sck-late".to_vec()));
        assert_eq!(outcome.backend, Some(CaptureBackend::Screencapturekit));
        assert_eq!(outcome.verified_window, Some(verified));
        assert!(!outcome.timed_out);
        assert_eq!(outcome.elapsed_ms, 3_800);
        assert_eq!(shell_calls.get(), 0);
        assert_eq!(sky_calls.get(), 0);
        assert_eq!(outcome.attempts.len(), 1);
        assert_eq!(outcome.attempts[0].outcome, CaptureAttemptOutcome::Ok);

        sck_release_slot.take().unwrap().send(()).unwrap();
        assert!(!sck_flag_slot
            .take()
            .unwrap()
            .recv_timeout(Duration::from_secs(5))
            .unwrap());
        wait_until_gate_open(&sck_gate);
    }

    #[test]
    fn sck_fast_error_and_empty_fall_back_to_skylight_but_timeout_does_not() {
        let t0 = Instant::now();
        let deadline = t0 + Duration::from_millis(5_000);

        // 1. Fast non-timeout error with shell disabled -> SkyLight succeeds.
        let clock = Cell::new(t0);
        let sck_gate = open_gate();
        let sky_gate = open_gate();
        let sck_rel = Cell::new(None);
        let sky_rel = Cell::new(None);
        let step = Cell::new(0u32);
        let outcome = capture_on_space_with(
            61,
            true,
            deadline,
            || clock.get(),
            |_| {
                let s = step.get();
                step.set(s + 1);
                match s {
                    0 => {
                        clock.set(t0 + Duration::from_millis(30));
                        RaceWait::Event(RaceEvent::Sck(Err(backend_err("unsupported filter"))))
                    }
                    1 => {
                        clock.set(t0 + Duration::from_millis(120));
                        RaceWait::Event(RaceEvent::Skylight(Ok(CapturedWindow::unverified(png(
                            b"sky-after-err".to_vec(),
                        )))))
                    }
                    other => panic!("unexpected wait step {other}"),
                }
            },
            |_, _| {
                let (flight, rel, _) = spawn_blocked_flight(&sck_gate, "test-sck-fast-err");
                sck_rel.set(Some(rel));
                Ok(SckFlight::Gate(flight))
            },
            |_, _| Err(backend_err("shell disabled")),
            |_, _| {
                let (flight, rel, _) = spawn_blocked_flight(&sky_gate, "test-sky-after-err");
                sky_rel.set(Some(rel));
                Ok(flight)
            },
        );
        assert_eq!(outcome.result.unwrap(), png(b"sky-after-err".to_vec()));
        assert_eq!(outcome.backend, Some(CaptureBackend::Skylight));
        assert!(!outcome.timed_out);
        sck_rel.take().unwrap().send(()).unwrap();
        sky_rel.take().unwrap().send(()).unwrap();
        wait_until_gate_open(&sck_gate);
        wait_until_gate_open(&sky_gate);

        // 2. Fast empty frame -> falls back to SkyLight when shell also fails.
        let clock = Cell::new(t0);
        let sck_gate = open_gate();
        let sky_gate = open_gate();
        let sck_rel = Cell::new(None);
        let sky_rel = Cell::new(None);
        let step = Cell::new(0u32);
        let outcome = capture_on_space_with(
            62,
            false,
            deadline,
            || clock.get(),
            |_| {
                let s = step.get();
                step.set(s + 1);
                match s {
                    0 => {
                        clock.set(t0 + Duration::from_millis(25));
                        RaceWait::Event(RaceEvent::Sck(Ok(Arc::new(CapturedWindow::unverified(
                            png(Vec::new()),
                        )))))
                    }
                    1 => {
                        clock.set(t0 + Duration::from_millis(140));
                        RaceWait::Event(RaceEvent::Skylight(Ok(CapturedWindow::unverified(png(
                            b"sky-after-empty".to_vec(),
                        )))))
                    }
                    other => panic!("unexpected wait step {other}"),
                }
            },
            |_, _| {
                let (flight, rel, _) = spawn_blocked_flight(&sck_gate, "test-sck-empty");
                sck_rel.set(Some(rel));
                Ok(SckFlight::Gate(flight))
            },
            |_, _| {
                clock.set(clock.get() + Duration::from_millis(40));
                Err(backend_err("shell failed"))
            },
            |_, _| {
                let (flight, rel, _) = spawn_blocked_flight(&sky_gate, "test-sky-after-empty");
                sky_rel.set(Some(rel));
                Ok(flight)
            },
        );
        assert_eq!(outcome.result.unwrap(), png(b"sky-after-empty".to_vec()));
        assert_eq!(outcome.backend, Some(CaptureBackend::Skylight));
        assert_eq!(outcome.attempts[0].outcome, CaptureAttemptOutcome::Empty);
        sck_rel.take().unwrap().send(()).unwrap();
        sky_rel.take().unwrap().send(()).unwrap();
        wait_until_gate_open(&sck_gate);
        wait_until_gate_open(&sky_gate);

        // 3. Explicit SCK Timeout event skips both screencapture and SkyLight even
        //    if wall-clock budget remains.
        let clock = Cell::new(t0);
        let sck_gate = open_gate();
        let sck_rel = Cell::new(None);
        let shell_calls = Cell::new(0u32);
        let sky_calls = Cell::new(0u32);
        let outcome = capture_on_space_with(
            63,
            false,
            deadline,
            || clock.get(),
            |_| {
                clock.set(t0 + Duration::from_millis(4_900));
                RaceWait::Event(RaceEvent::Sck(Err(BackendAttemptError {
                    outcome: CaptureAttemptOutcome::Timeout,
                    error: anyhow::anyhow!("sck timed out"),
                })))
            },
            |_, _| {
                let (flight, rel, _) = spawn_blocked_flight(&sck_gate, "test-sck-timeout-err");
                sck_rel.set(Some(rel));
                Ok(SckFlight::Gate(flight))
            },
            |_, _| {
                shell_calls.set(shell_calls.get() + 1);
                Err(backend_err("shell must not run after SCK timeout"))
            },
            |_, _| {
                sky_calls.set(sky_calls.get() + 1);
                Err(backend_err("skylight must not run after SCK timeout"))
            },
        );
        assert!(outcome.result.is_err());
        assert!(outcome.timed_out);
        assert_eq!(shell_calls.get(), 0);
        assert_eq!(sky_calls.get(), 0);
        assert_eq!(outcome.attempts[0].outcome, CaptureAttemptOutcome::Timeout);
        assert_eq!(
            outcome.attempts[2].outcome,
            CaptureAttemptOutcome::SkippedBudget
        );
        sck_rel.take().unwrap().send(()).unwrap();
        wait_until_gate_open(&sck_gate);
    }

    #[test]
    fn sck_non_timeout_error_still_falls_back_to_screencapture() {
        let t0 = Instant::now();
        let clock = Cell::new(t0);
        let deadline = t0 + Duration::from_millis(5_000);
        let sck_gate = open_gate();
        let (sck_release_slot, _) = (Cell::new(None), Cell::new(None::<()>));
        let shell_calls = Cell::new(0u32);
        let sky_calls = Cell::new(0u32);

        let outcome = capture_on_space_with(
            99,
            false,
            deadline,
            || clock.get(),
            |_| {
                clock.set(t0 + Duration::from_millis(20));
                RaceWait::Event(RaceEvent::Sck(Err(backend_err("unsupported filter"))))
            },
            |_, _| {
                let (flight, release, _flag_rx) = spawn_blocked_flight(&sck_gate, "test-sck-err");
                sck_release_slot.set(Some(release));
                Ok(SckFlight::Gate(flight))
            },
            |wid, shell_deadline| {
                shell_calls.set(shell_calls.get() + 1);
                // 4,980 ms remaining minus 1,000 ms SkyLight reserve = 3,980 ms.
                assert_eq!(
                    shell_deadline.duration_since(clock.get()),
                    Duration::from_millis(3_980)
                );
                clock.set(clock.get() + Duration::from_millis(40));
                Ok(png(format!("shell-{wid}").into_bytes()))
            },
            |_, _| {
                sky_calls.set(sky_calls.get() + 1);
                Err(backend_err("skylight must not run when shell succeeds"))
            },
        );

        assert_eq!(outcome.result.unwrap(), png(b"shell-99".to_vec()));
        assert_eq!(outcome.backend, Some(CaptureBackend::Screencapture));
        assert!(!outcome.timed_out);
        assert_eq!(shell_calls.get(), 1);
        assert_eq!(sky_calls.get(), 0);
        assert_eq!(outcome.attempts[0].outcome, CaptureAttemptOutcome::Error);
        assert_eq!(outcome.attempts[1].outcome, CaptureAttemptOutcome::Ok);
        sck_release_slot.take().unwrap().send(()).unwrap();
        wait_until_gate_open(&sck_gate);
    }

    #[test]
    fn sck_busy_uses_screencapture_while_stalled_and_timeout_skip_it() {
        let t0 = Instant::now();
        let deadline = t0 + Duration::from_millis(5_000);

        // Healthy concurrent `Busy` contention must still fall back to
        // `screencapture` instead of jumping straight to SkyLight.
        let clock = Cell::new(t0);
        let shell_calls = Cell::new(0u32);
        let sky_calls = Cell::new(0u32);
        let outcome = capture_on_space_with(
            54,
            false,
            deadline,
            || clock.get(),
            |_| panic!("must not wait on channel when start_sck fails fast"),
            |_, _| {
                Err(BackendAttemptError {
                    outcome: CaptureAttemptOutcome::Busy,
                    error: anyhow::anyhow!("capture already in flight"),
                })
            },
            |wid, _| {
                shell_calls.set(shell_calls.get() + 1);
                clock.set(t0 + Duration::from_millis(50));
                Ok(png(format!("shell-{wid}").into_bytes()))
            },
            |_, _| {
                sky_calls.set(sky_calls.get() + 1);
                Err(backend_err("skylight must not run when shell succeeds"))
            },
        );
        assert_eq!(outcome.backend, Some(CaptureBackend::Screencapture));
        assert_eq!(outcome.result.unwrap(), png(b"shell-54".to_vec()));
        assert_eq!(shell_calls.get(), 1);
        assert_eq!(sky_calls.get(), 0);
        assert_eq!(outcome.attempts[0].outcome, CaptureAttemptOutcome::Busy);
        assert_eq!(outcome.attempts[1].outcome, CaptureAttemptOutcome::Ok);

        // A `Stalled` worker (timed-out worker still holding the gate) skips
        // both `screencapture` and SkyLight instead of issuing another blocking
        // capture against a saturated WindowServer.
        let clock = Cell::new(t0);
        let shell_calls = Cell::new(0u32);
        let sky_calls = Cell::new(0u32);
        let outcome = capture_on_space_with(
            55,
            false,
            deadline,
            || clock.get(),
            |_| panic!("must not wait on channel when start_sck fails fast with Stalled"),
            |_, _| {
                Err(BackendAttemptError {
                    outcome: CaptureAttemptOutcome::Stalled,
                    error: anyhow::anyhow!("still blocked"),
                })
            },
            |_, _| {
                shell_calls.set(shell_calls.get() + 1);
                Err(backend_err("shell must be skipped when SCK is stalled"))
            },
            |_, _| {
                sky_calls.set(sky_calls.get() + 1);
                Err(backend_err("skylight must be skipped when SCK is stalled"))
            },
        );
        assert!(outcome.result.is_err());
        assert!(outcome.timed_out);
        assert_eq!(outcome.backend, None);
        assert_eq!(shell_calls.get(), 0);
        assert_eq!(sky_calls.get(), 0);
        assert_eq!(outcome.attempts.len(), 3);
        assert_eq!(outcome.attempts[0].outcome, CaptureAttemptOutcome::Stalled);
        assert_eq!(
            outcome.attempts[1].outcome,
            CaptureAttemptOutcome::SkippedBudget
        );
        assert_eq!(
            outcome.attempts[2].outcome,
            CaptureAttemptOutcome::SkippedBudget
        );
        assert_eq!(
            outcome.attempts[2].detail.as_deref(),
            Some("skipped SkyLight after ScreenCaptureKit timeout or stall")
        );

        // SCK hangs past deadline -> SCK gate is expired/stalled, SkyLight is never launched.
        let sck_gate = open_gate();
        let sck_rel = Cell::new(None);
        let sck_flag = Cell::new(None);
        let sky_calls = Cell::new(0u32);
        let clock = Cell::new(t0);
        let outcome = capture_on_space_with(
            56,
            false,
            deadline,
            || clock.get(),
            |until| {
                assert_eq!(until, deadline);
                clock.set(until);
                RaceWait::Timeout
            },
            |_, _| {
                let (flight, rel, flag) = spawn_blocked_flight(&sck_gate, "test-sck-hang");
                sck_rel.set(Some(rel));
                sck_flag.set(Some(flag));
                Ok(SckFlight::Gate(flight))
            },
            |_, _| Err(backend_err("shell must not run")),
            |_, _| {
                sky_calls.set(sky_calls.get() + 1);
                Err(backend_err("skylight must not hedge"))
            },
        );
        assert!(outcome.result.is_err());
        assert!(outcome.timed_out);
        assert_eq!(outcome.backend, None);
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
        assert!(matches!(
            sck_gate.try_acquire_for(1),
            Err(Refusal::Busy {
                stalled: Some(_),
                ..
            })
        ));
        sck_rel.take().unwrap().send(()).unwrap();
        assert!(sck_flag
            .take()
            .unwrap()
            .recv_timeout(Duration::from_secs(5))
            .unwrap());
        wait_until_gate_open(&sck_gate);
    }

    fn test_cgimage_of_size(width: usize, height: usize) -> core_graphics::image::CGImage {
        use core_graphics::base::{kCGBitmapByteOrder32Big, kCGImageAlphaPremultipliedLast};
        use core_graphics::color_space::CGColorSpace;
        use core_graphics::context::CGContext;

        let ctx = CGContext::create_bitmap_context(
            None,
            width,
            height,
            8,
            width * 4,
            &CGColorSpace::create_device_rgb(),
            kCGImageAlphaPremultipliedLast | kCGBitmapByteOrder32Big,
        );
        ctx.create_image().expect("image from bitmap")
    }

    #[test]
    fn skylight_frame_validation_rejects_display_clipped_before_rgba_readback() {
        let bounds = crate::windows::WindowBounds {
            x: 0.0,
            y: 25.0,
            width: 700.0,
            height: 892.0,
        };
        let clipped_1x = validate_skylight_frame_bounds(77, Some(&bounds), 700, 737)
            .expect_err("display-clipped 1x SkyLight frame must be rejected");
        assert!(
            clipped_1x.to_string().contains("display-clipped"),
            "{clipped_1x}"
        );
        assert!(validate_skylight_frame_bounds(77, Some(&bounds), 1400, 1474).is_err());
        assert!(validate_skylight_frame_bounds(77, Some(&bounds), 700, 892).is_ok());
        assert!(validate_skylight_frame_bounds(77, Some(&bounds), 1400, 1784).is_ok());
        assert!(validate_skylight_frame_bounds(77, None, 700, 737).is_ok());
        assert!(validate_skylight_frame_bounds(77, None, 900, 600).is_ok());

        // Clipped CGImage must fail before RGBA readback is called.
        let clipped_img = test_cgimage_of_size(700, 737);
        let readbacks = Cell::new(0u32);
        let err = decode_skylight_image_for_bounds(77, Some(&bounds), &clipped_img, |_, _| {
            readbacks.set(readbacks.get() + 1);
            panic!("RGBA readback must not run for a clipped SkyLight frame");
        })
        .expect_err("clipped CGImage must be rejected");
        assert!(err.to_string().contains("display-clipped"), "{err}");
        assert_eq!(readbacks.get(), 0);

        // Matching CGImage proceeds to RGBA readback.
        let matching_img = test_cgimage_of_size(700, 892);
        let ok = decode_skylight_image_for_bounds(77, Some(&bounds), &matching_img, |img, _| {
            readbacks.set(readbacks.get() + 1);
            Ok(RgbaFrame {
                width: img.width() as u32,
                height: img.height() as u32,
                rgba: vec![255; 4],
            })
        })
        .expect("matching CGImage must decode");
        assert_eq!(readbacks.get(), 1);
        assert_eq!(ok.dimensions().unwrap(), (700, 892));
    }

    #[test]
    fn skylight_bounds_validation_is_off_space_only_and_falls_back_on_clipped() {
        let stale_desc = described(0.0, 25.0, 700.0, 892.0);
        assert_eq!(skylight_validation_bounds(false, Some(&stale_desc)), None);
        assert_eq!(
            skylight_validation_bounds(true, Some(&stale_desc)),
            Some(stale_desc.bounds.clone())
        );
        assert_eq!(skylight_validation_bounds(true, None), None);

        let deadline = Instant::now() + Duration::from_secs(5);

        // Off-Space passes preflight bounds: a clipped SkyLight frame is
        // rejected before RGBA readback so ScreenCaptureKit runs and succeeds.
        let clipped_img = test_cgimage_of_size(700, 737);
        let off_space_bounds = skylight_validation_bounds(true, Some(&stale_desc));
        let sck_calls = Cell::new(0u32);
        let off_outcome = capture_window_with_budget(
            77,
            true,
            deadline,
            |wid, _| {
                sck_calls.set(sck_calls.get() + 1);
                Ok(png(format!("sck-{wid}").into_bytes()))
            },
            |_, _| Err(backend_err("shell must not run when SCK succeeds")),
            |wid, _| {
                decode_skylight_image_for_bounds(
                    wid,
                    off_space_bounds.as_ref(),
                    &clipped_img,
                    |_, _| panic!("clipped off-Space frame must skip RGBA readback"),
                )
                .map_err(|err| map_skylight_worker_error(NativeWorkerError::Failed(err)))
            },
        );
        assert_eq!(off_outcome.backend, Some(CaptureBackend::Screencapturekit));
        assert_eq!(off_outcome.result.unwrap(), png(b"sck-77".to_vec()));
        assert_eq!(sck_calls.get(), 1);
        assert_eq!(off_outcome.attempts[0].backend, CaptureBackend::Skylight);
        assert_eq!(
            off_outcome.attempts[0].outcome,
            CaptureAttemptOutcome::Error
        );
        assert!(off_outcome.attempts[0]
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("display-clipped")));
        assert_eq!(
            off_outcome.attempts[1].backend,
            CaptureBackend::Screencapturekit
        );
        assert_eq!(off_outcome.attempts[1].outcome, CaptureAttemptOutcome::Ok);

        // On-Space passes `None`: terminal SkyLight does not reject a resized
        // frame against stale preflight bounds.
        let resized_img = test_cgimage_of_size(900, 600);
        let on_space_bounds = skylight_validation_bounds(false, Some(&stale_desc));
        assert!(on_space_bounds.is_none());
        let readbacks = Cell::new(0u32);
        let t0 = Instant::now();
        let clock = Cell::new(t0);
        let sky_gate = open_gate();
        let sky_release = Cell::new(None);
        let on_outcome = capture_on_space_with(
            77,
            false,
            t0 + Duration::from_secs(5),
            || clock.get(),
            |_| {
                let decoded = decode_skylight_image_for_bounds(
                    77,
                    on_space_bounds.as_ref(),
                    &resized_img,
                    |img, _| {
                        readbacks.set(readbacks.get() + 1);
                        Ok(RgbaFrame {
                            width: img.width() as u32,
                            height: img.height() as u32,
                            rgba: vec![255; 4],
                        })
                    },
                )
                .map(CapturedWindow::unverified)
                .map_err(|err| map_skylight_worker_error(NativeWorkerError::Failed(err)));
                RaceWait::Event(RaceEvent::Skylight(decoded))
            },
            |_, _| Err(backend_err("sck unavailable")),
            |_, _| Err(backend_err("shell unavailable")),
            |_, _| {
                let (flight, release, _) = spawn_blocked_flight(&sky_gate, "test-sky-on-space");
                sky_release.set(Some(release));
                Ok(flight)
            },
        );
        assert_eq!(on_outcome.backend, Some(CaptureBackend::Skylight));
        assert!(on_outcome.result.is_ok(), "{:?}", on_outcome.result);
        assert_eq!(readbacks.get(), 1);
        sky_release.take().unwrap().send(()).unwrap();
        wait_until_gate_open(&sky_gate);
    }

    #[test]
    fn sck_timeout_preserves_valid_window_capture_plan() {
        let t0 = Instant::now();
        let id1 = test_window_identity(true, 0, 800.0);
        let id2 = test_window_identity(true, 0, 900.0);
        let plan_cache: Mutex<TimedCache<u32, (WindowCaptureIdentity, Arc<&str>)>> = Mutex::new(
            TimedCache::new(WINDOW_PLAN_CACHE_TTL, WINDOW_PLAN_CACHE_CAPACITY),
        );
        let display_cache: Mutex<MainDisplayCache<u32, u32>> =
            Mutex::new(MainDisplayCache::new(DISPLAY_HANDLE_CACHE_TTL));
        let plan = Arc::new("plan-1");
        plan_cache
            .lock()
            .unwrap()
            .insert_at(7, (id1, Arc::clone(&plan)), t0);

        // Simulated bounded-worker timeout (both display-only callback and direct
        // run_bounded_worker timeout) preserves the cached window plan.
        let _ = finish_bounded_worker_with::<u8, _>(
            Err(NativeWorkerError::TimedOut("sck timed out".into())),
            || clear_main_display_cache(&display_cache, drop),
        );
        let (stored_id, stored_plan) = plan_cache
            .lock()
            .unwrap()
            .get_cloned_at(&7, t0 + Duration::from_secs(30))
            .expect("plan survives transient timeout and remains fresh at 30 s");
        assert_eq!(stored_id, id1);
        assert!(Arc::ptr_eq(&stored_plan, &plan));

        // Identity mismatch evicts the stale entry.
        {
            let mut guard = plan_cache.lock().unwrap();
            let (cached_id, _) = guard
                .get_cloned_at(&7, t0 + Duration::from_secs(31))
                .unwrap();
            assert_ne!(cached_id, id2);
            assert!(guard.remove_if(&7, |(id, _)| *id != id2));
            assert_eq!(guard.len(), 0);
        }

        // Expiry at 60 s evicts the entry.
        plan_cache
            .lock()
            .unwrap()
            .insert_at(7, (id1, Arc::clone(&plan)), t0);
        assert!(plan_cache
            .lock()
            .unwrap()
            .get_cloned_at(&7, t0 + WINDOW_PLAN_CACHE_TTL)
            .is_none());

        // Consent refusal still clears the window plan cache.
        plan_cache
            .lock()
            .unwrap()
            .insert_at(7, (id1, Arc::clone(&plan)), t0);
        assert!(check_capture_consent_with(
            || Some("denied".into()),
            || clear_timed_cache(&plan_cache, drop),
        )
        .is_err());
        assert_eq!(plan_cache.lock().unwrap().len(), 0);
    }

    /// The hosted macOS release-gate geometry: the AppKit harness window is
    /// 700x892 pt at y=31 on a 1024x768 pt display, so 155 pt hang past the
    /// bottom edge. It has no display-cropped binding, so its plan must come
    /// from the unfiltered enumeration, whose window filter covers the whole
    /// window rather than its on-display 700x737 pt part.
    #[test]
    fn window_hanging_past_display_edge_uses_unfiltered_shareable_content() {
        let display = DisplayCandidate {
            display_id: 1,
            frame: screencapturekit::cg::CGRect::new(0.0, 0.0, 1024.0, 768.0),
            scale_bits: scale_to_bits(1.0),
            known_scale: Some(1.0),
            is_mirrored: false,
        };
        let identity_at = |frame: screencapturekit::cg::CGRect| {
            WindowCaptureIdentity::new(
                WindowCaptureMode::Snapshot,
                42,
                0,
                true,
                frame,
                window_display_binding(WindowCaptureMode::Snapshot, true, frame, &[display], 1),
            )
        };

        let hanging = identity_at(screencapturekit::cg::CGRect::new(162.0, 31.0, 700.0, 892.0));
        assert_eq!(hanging.display_id, None);
        assert_eq!(
            ShareableContentQuery::for_identity(hanging, true),
            ShareableContentQuery::All
        );

        let contained = identity_at(screencapturekit::cg::CGRect::new(162.0, 31.0, 700.0, 600.0));
        assert_eq!(contained.display_id, Some(1));
        assert_eq!(
            ShareableContentQuery::for_identity(contained, true),
            ShareableContentQuery::VisibleNonDesktop
        );
        // When display cropping is disabled (e.g. transparent display-crop
        // fallback), even a contained window uses the unfiltered enumeration.
        assert_eq!(
            ShareableContentQuery::for_identity(contained, false),
            ShareableContentQuery::All
        );

        // A window spanning two displays has no single-display binding and
        // must use the unfiltered enumeration.
        let second_display = DisplayCandidate {
            display_id: 2,
            frame: screencapturekit::cg::CGRect::new(1024.0, 0.0, 1024.0, 768.0),
            scale_bits: scale_to_bits(1.0),
            known_scale: Some(1.0),
            is_mirrored: false,
        };
        let spanning_frame = screencapturekit::cg::CGRect::new(800.0, 31.0, 600.0, 600.0);
        let spanning = WindowCaptureIdentity::new(
            WindowCaptureMode::Snapshot,
            42,
            0,
            true,
            spanning_frame,
            window_display_binding(
                WindowCaptureMode::Snapshot,
                true,
                spanning_frame,
                &[display, second_display],
                1,
            ),
        );
        assert_eq!(spanning.display_id, None);
        assert_eq!(
            ShareableContentQuery::for_identity(spanning, true),
            ShareableContentQuery::All
        );

        // A live stream never crops to a display, so it never filters either.
        let stream_frame = screencapturekit::cg::CGRect::new(162.0, 31.0, 700.0, 600.0);
        let stream = WindowCaptureIdentity::new(
            WindowCaptureMode::LiveStream,
            42,
            0,
            true,
            stream_frame,
            window_display_binding(
                WindowCaptureMode::LiveStream,
                true,
                stream_frame,
                &[display],
                1,
            ),
        );
        assert_eq!(
            ShareableContentQuery::for_identity(stream, true),
            ShareableContentQuery::All
        );
        assert_eq!(
            ShareableContentQuery::for_identity(stream, false),
            ShareableContentQuery::All
        );
    }

    #[test]
    fn desktop_independent_plan_refuses_a_content_rect_that_is_not_the_window() {
        let frame = screencapturekit::cg::CGRect::new(162.0, 31.0, 700.0, 892.0);

        // The observed failure: content rect clipped to the on-display part.
        let clipped = screencapturekit::cg::CGRect::new(162.0, 31.0, 700.0, 737.0);
        let error = desktop_independent_content_size(753, frame, clipped).unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("window id 753"), "{message}");
        assert!(message.contains("700.00x737.00"), "{message}");
        assert!(message.contains("700.00x892.00"), "{message}");
        assert!(message.contains("different surface"), "{message}");

        // Another surface, such as a parent window around a sheet, is refused too.
        let wider = screencapturekit::cg::CGRect::new(0.0, 0.0, 880.0, 892.0);
        let wider_message = format!(
            "{:#}",
            desktop_independent_content_size(753, frame, wider).unwrap_err()
        );
        assert!(
            wider_message.contains("different surface"),
            "{wider_message}"
        );

        // The whole window, allowing sub-point rounding up to the exact 1.0 pt
        // tolerance boundary, is accepted.
        assert_eq!(
            desktop_independent_content_size(753, frame, frame).unwrap(),
            (700.0, 892.0)
        );
        let rounded = screencapturekit::cg::CGRect::new(162.0, 31.0, 700.5, 891.5);
        assert_eq!(
            desktop_independent_content_size(753, frame, rounded).unwrap(),
            (700.5, 891.5)
        );
        let at_upper_tol = screencapturekit::cg::CGRect::new(162.0, 31.0, 701.0, 893.0);
        assert_eq!(
            desktop_independent_content_size(753, frame, at_upper_tol).unwrap(),
            (701.0, 893.0)
        );
        let at_lower_tol = screencapturekit::cg::CGRect::new(162.0, 31.0, 699.0, 891.0);
        assert_eq!(
            desktop_independent_content_size(753, frame, at_lower_tol).unwrap(),
            (699.0, 891.0)
        );

        // Anything strictly beyond the 1.0 pt tolerance boundary is refused.
        for over_tol in [
            screencapturekit::cg::CGRect::new(162.0, 31.0, 701.001, 892.0),
            screencapturekit::cg::CGRect::new(162.0, 31.0, 698.999, 892.0),
            screencapturekit::cg::CGRect::new(162.0, 31.0, 700.0, 893.001),
            screencapturekit::cg::CGRect::new(162.0, 31.0, 700.0, 890.999),
        ] {
            assert!(
                desktop_independent_content_size(753, frame, over_tol).is_err(),
                "expected refusal for {}x{}",
                over_tol.size.width,
                over_tol.size.height
            );
        }

        // An unusable content rect (empty, negative, or NaN) falls back to the
        // verified frame.
        let empty = screencapturekit::cg::CGRect::new(0.0, 0.0, 0.0, 0.0);
        let neg_rect = screencapturekit::cg::CGRect::new(0.0, 0.0, -700.0, 892.0);
        let nan_rect = screencapturekit::cg::CGRect::new(0.0, 0.0, f64::NAN, 892.0);
        for unusable in [empty, neg_rect, nan_rect] {
            assert_eq!(
                desktop_independent_content_size(753, frame, unusable).unwrap(),
                (700.0, 892.0)
            );
        }

        // An unusable frame (NaN, 0x0, negative, or non-finite) fails closed
        // even when content_rect is empty or looks valid.
        for bad_frame in [
            screencapturekit::cg::CGRect::new(0.0, 0.0, f64::NAN, 892.0),
            screencapturekit::cg::CGRect::new(0.0, 0.0, 700.0, f64::NAN),
            screencapturekit::cg::CGRect::new(0.0, 0.0, 0.0, 0.0),
            screencapturekit::cg::CGRect::new(0.0, 0.0, -700.0, 892.0),
            screencapturekit::cg::CGRect::new(0.0, 0.0, 700.0, -1.0),
            screencapturekit::cg::CGRect::new(0.0, 0.0, f64::INFINITY, 892.0),
        ] {
            assert!(desktop_independent_content_size(753, bad_frame, empty).is_err());
            assert!(desktop_independent_content_size(753, bad_frame, frame).is_err());
        }
    }

    #[test]
    fn visible_normal_window_uses_filtered_shareable_content_options() {
        let visible_normal = test_window_identity(true, 0, 800.0);
        let off_screen = test_window_identity(false, 0, 800.0);
        let desktop_layer = test_window_identity(true, -1, 800.0);

        assert_eq!(
            ShareableContentQuery::for_identity(visible_normal, true),
            ShareableContentQuery::VisibleNonDesktop
        );
        assert_eq!(
            ShareableContentQuery::for_identity(visible_normal, false),
            ShareableContentQuery::All
        );
        assert_eq!(
            ShareableContentQuery::for_identity(off_screen, true),
            ShareableContentQuery::All
        );
        assert_eq!(
            ShareableContentQuery::for_identity(desktop_layer, true),
            ShareableContentQuery::All
        );

        // Hit on fresh filtered query skips unfiltered enumeration.
        let calls = std::cell::RefCell::new(Vec::new());
        let found = resolve_shareable_window_with(
            visible_normal,
            true,
            || true,
            || {
                calls
                    .borrow_mut()
                    .push(ShareableContentQuery::VisibleNonDesktop);
                Ok(ShareableContentLookup {
                    content: Arc::new(vec![10u32]),
                    reused: false,
                })
            },
            || {
                calls.borrow_mut().push(ShareableContentQuery::All);
                Ok(vec![])
            },
            |_, _| panic!("fresh fetch must not invalidate cache"),
            |list, _| {
                Ok(if list.contains(&10) {
                    ShareableWindowMatch::Ready(10)
                } else {
                    ShareableWindowMatch::Missing
                })
            },
        )
        .unwrap();
        assert!(matches!(found, ShareableWindowMatch::Ready(10)));
        assert_eq!(
            *calls.borrow(),
            vec![ShareableContentQuery::VisibleNonDesktop]
        );

        // Miss on fresh filtered query falls back once to unfiltered when budget remains.
        calls.borrow_mut().clear();
        let found = resolve_shareable_window_with(
            visible_normal,
            true,
            || true,
            || {
                calls
                    .borrow_mut()
                    .push(ShareableContentQuery::VisibleNonDesktop);
                Ok(ShareableContentLookup {
                    content: Arc::new(vec![]),
                    reused: false,
                })
            },
            || {
                calls.borrow_mut().push(ShareableContentQuery::All);
                Ok(vec![10u32])
            },
            |_, _| panic!("fresh fetch must not invalidate cache"),
            |list, _| {
                Ok(if list.contains(&10) {
                    ShareableWindowMatch::Ready(10)
                } else {
                    ShareableWindowMatch::Missing
                })
            },
        )
        .unwrap();
        assert!(matches!(found, ShareableWindowMatch::Ready(10)));
        assert_eq!(
            *calls.borrow(),
            vec![
                ShareableContentQuery::VisibleNonDesktop,
                ShareableContentQuery::All
            ]
        );

        // Miss on fresh filtered query does not fall back when budget is exhausted.
        calls.borrow_mut().clear();
        let found = resolve_shareable_window_with(
            visible_normal,
            true,
            || false,
            || {
                calls
                    .borrow_mut()
                    .push(ShareableContentQuery::VisibleNonDesktop);
                Ok(ShareableContentLookup {
                    content: Arc::new(vec![]),
                    reused: false,
                })
            },
            || {
                calls.borrow_mut().push(ShareableContentQuery::All);
                Ok(vec![10u32])
            },
            |_, _| panic!("fresh fetch must not invalidate cache"),
            |list, _| {
                Ok(if list.contains(&10) {
                    ShareableWindowMatch::Ready(10)
                } else {
                    ShareableWindowMatch::Missing
                })
            },
        )
        .unwrap();
        assert!(matches!(found, ShareableWindowMatch::Missing));
        assert_eq!(
            *calls.borrow(),
            vec![ShareableContentQuery::VisibleNonDesktop]
        );

        // Off-screen window starts directly with unfiltered query and does not retry.
        calls.borrow_mut().clear();
        let found = resolve_shareable_window_with(
            off_screen,
            true,
            || true,
            || {
                calls
                    .borrow_mut()
                    .push(ShareableContentQuery::VisibleNonDesktop);
                Ok(ShareableContentLookup {
                    content: Arc::new(vec![10u32]),
                    reused: false,
                })
            },
            || {
                calls.borrow_mut().push(ShareableContentQuery::All);
                Ok(vec![])
            },
            |_, _| panic!("unfiltered query must not invalidate filtered cache"),
            |list, _| {
                Ok(if list.contains(&10) {
                    ShareableWindowMatch::Ready(10)
                } else {
                    ShareableWindowMatch::Missing
                })
            },
        )
        .unwrap();
        assert!(matches!(found, ShareableWindowMatch::Missing));
        assert_eq!(*calls.borrow(), vec![ShareableContentQuery::All]);

        // Visible window with display cropping disabled skips filtered query.
        calls.borrow_mut().clear();
        let found = resolve_shareable_window_with(
            visible_normal,
            false,
            || true,
            || {
                calls
                    .borrow_mut()
                    .push(ShareableContentQuery::VisibleNonDesktop);
                Ok(ShareableContentLookup {
                    content: Arc::new(vec![]),
                    reused: false,
                })
            },
            || {
                calls.borrow_mut().push(ShareableContentQuery::All);
                Ok(vec![10u32])
            },
            |_, _| panic!("unfiltered query must not invalidate filtered cache"),
            |list, _| {
                Ok(if list.contains(&10) {
                    ShareableWindowMatch::Ready(10)
                } else {
                    ShareableWindowMatch::Missing
                })
            },
        )
        .unwrap();
        assert!(matches!(found, ShareableWindowMatch::Ready(10)));
        assert_eq!(*calls.borrow(), vec![ShareableContentQuery::All]);
    }

    #[test]
    fn preflight_description_skips_redundant_describe_window() {
        let desc = test_window_description(42);
        let expected = test_window_identity(true, 0, 800.0);
        let live_calls = Cell::new(0u32);

        let got = resolve_window_capture_identity_with(
            42,
            Some(&desc),
            |d| {
                assert_eq!(d.window_id, 42);
                expected
            },
            || {
                live_calls.set(live_calls.get() + 1);
                Ok(expected)
            },
        )
        .unwrap();
        assert_eq!(got, expected);
        assert_eq!(live_calls.get(), 0);

        // Missing or mismatched preflight falls back to live describe_window.
        let other = test_window_description(99);
        for pre in [None, Some(&other)] {
            resolve_window_capture_identity_with(
                42,
                pre,
                |_| panic!("mismatched preflight must not be used"),
                || {
                    live_calls.set(live_calls.get() + 1);
                    Ok(expected)
                },
            )
            .unwrap();
        }
        assert_eq!(live_calls.get(), 2);
    }

    #[test]
    fn window_parent_cache_contract() {
        let short_ttl = window_parent_cache_ttl(false);
        let long_ttl = window_parent_cache_ttl(true);
        assert_eq!(short_ttl, WINDOW_PARENT_CACHE_TTL);
        assert_eq!(long_ttl, WINDOW_PARENT_CACHE_CONNECTED_TTL);

        let cache = Mutex::new(WindowParentCache::new());
        let t0 = Instant::now();
        let queries = Cell::new(0u32);
        // Unavailable/missing query (None) is cached fail-closed while
        // (pid, windows_epoch) and TTL match, and invalidated on epoch/pid
        // change, explicit invalidation, or TTL expiry.
        assert_eq!(
            cached_window_parent_with(&cache, 10, 50, 1, short_ttl, t0, |_| {
                queries.set(queries.get() + 1);
                None
            }),
            None
        );
        assert_eq!(
            cached_window_parent_with(
                &cache,
                10,
                50,
                1,
                short_ttl,
                t0 + Duration::from_secs(4),
                |_| panic!("negative parent cache entry must hit when pid, epoch, and TTL match")
            ),
            None
        );
        // Explicit per-window invalidation clears the cached negative entry.
        cache.lock().unwrap().invalidate_window(10);
        // Successful query (including titled child/modal windows) is cached
        // while (pid, windows_epoch) and TTL match.
        assert_eq!(
            cached_window_parent_with(&cache, 10, 50, 1, short_ttl, t0, |_| {
                queries.set(queries.get() + 1);
                Some(None)
            }),
            Some(None)
        );
        assert_eq!(
            cached_window_parent_with(
                &cache,
                10,
                50,
                1,
                short_ttl,
                t0 + Duration::from_secs(4),
                |_| { panic!("parent cache must hit when pid, epoch, and TTL match") }
            ),
            Some(None)
        );
        // Epoch change invalidates immediately.
        assert_eq!(
            cached_window_parent_with(
                &cache,
                10,
                50,
                2,
                short_ttl,
                t0 + Duration::from_secs(4),
                |_| {
                    queries.set(queries.get() + 1);
                    Some(Some(99))
                }
            ),
            Some(Some(99))
        );
        // PID change invalidates immediately.
        assert_eq!(
            cached_window_parent_with(
                &cache,
                10,
                51,
                2,
                short_ttl,
                t0 + Duration::from_secs(4),
                |_| {
                    queries.set(queries.get() + 1);
                    Some(None)
                }
            ),
            Some(None)
        );
        // Disconnected short TTL expiry refreshes (and negative entry also
        // expires and is invalidated by epoch bump).
        assert_eq!(
            cached_window_parent_with(
                &cache,
                10,
                51,
                2,
                short_ttl,
                t0 + Duration::from_secs(10),
                |_| {
                    queries.set(queries.get() + 1);
                    Some(None)
                }
            ),
            Some(None)
        );
        // Connected TTL stays warm while windows_epoch is steady, then expires.
        assert_eq!(
            cached_window_parent_with(
                &cache,
                10,
                51,
                2,
                long_ttl,
                t0 + Duration::from_secs(40),
                |_| { panic!("connected parent cache must stay warm while epoch is steady") }
            ),
            Some(None)
        );
        assert_eq!(
            cached_window_parent_with(
                &cache,
                10,
                51,
                2,
                long_ttl,
                t0 + Duration::from_secs(75),
                |_| {
                    queries.set(queries.get() + 1);
                    Some(Some(12))
                }
            ),
            Some(Some(12))
        );
        // Mid-flight invalidation prevents storing a stale result.
        assert_eq!(
            cached_window_parent_with(
                &cache,
                11,
                51,
                2,
                long_ttl,
                t0 + Duration::from_secs(75),
                |_| {
                    queries.set(queries.get() + 1);
                    cache.lock().unwrap().invalidate_all();
                    None
                }
            ),
            None
        );
        assert_eq!(
            cached_window_parent_with(
                &cache,
                11,
                51,
                2,
                long_ttl,
                t0 + Duration::from_secs(75),
                |_| {
                    queries.set(queries.get() + 1);
                    Some(None)
                }
            ),
            Some(None)
        );
        // Capacity stays bounded by evicting the oldest entry.
        cache.lock().unwrap().invalidate_all();
        for i in 0..=(MAX_WINDOW_PARENT_CACHE_ENTRIES as u32) {
            let _ = cached_window_parent_with(
                &cache,
                1000 + i,
                51,
                2,
                long_ttl,
                t0 + Duration::from_millis(u64::from(i)),
                |_| None,
            );
        }
        assert_eq!(
            cache.lock().unwrap().entries.len(),
            MAX_WINDOW_PARENT_CACHE_ENTRIES
        );
        assert!(!cache.lock().unwrap().entries.contains_key(&1000));
        assert_eq!(queries.get(), 8);
    }

    #[test]
    fn active_display_cache_ttl_uses_observer_window_only_when_callback_and_main_queue_ready() {
        assert_eq!(
            active_display_cache_ttl(false, false),
            ACTIVE_DISPLAY_CACHE_TTL
        );
        assert_eq!(
            active_display_cache_ttl(true, false),
            ACTIVE_DISPLAY_CACHE_TTL
        );
        assert_eq!(
            active_display_cache_ttl(false, true),
            ACTIVE_DISPLAY_CACHE_TTL
        );
        assert_eq!(
            active_display_cache_ttl(true, true),
            ACTIVE_DISPLAY_CACHE_OBSERVER_TTL
        );

        let before = display_reconfig_generation();
        trigger_display_reconfiguration_for_test();
        assert!(display_reconfig_generation() > before);
    }

    #[test]
    fn active_display_cache_hits_expires_and_invalidates_on_reconfiguration() {
        let cache = Mutex::new(ActiveDisplayCache::new());
        let t0 = Instant::now();
        let clock = Cell::new(t0);
        let fetches = Cell::new(0u32);
        let candidate = |id: u32| DisplayCandidate {
            display_id: id,
            frame: screencapturekit::cg::CGRect::new(0.0, 0.0, 1920.0, 1080.0),
            scale_bits: scale_to_bits(2.0),

            known_scale: Some(2.0),
            is_mirrored: false,
        };

        // Failed fetch (None) is not cached.
        assert_eq!(candidate(1).known_scale, Some(2.0));
        assert!(active_display_snapshot_with(
            &cache,
            ACTIVE_DISPLAY_CACHE_TTL,
            || clock.get(),
            || {
                fetches.set(fetches.get() + 1);
                None
            }
        )
        .is_none());

        // First successful fetch populates cache; subsequent call within 5 s hits cache.
        let first = active_display_snapshot_with(
            &cache,
            ACTIVE_DISPLAY_CACHE_TTL,
            || clock.get(),
            || {
                fetches.set(fetches.get() + 1);
                Some((1, vec![candidate(1)]))
            },
        )
        .unwrap();
        assert_eq!(first, (1, vec![candidate(1)]));

        clock.set(t0 + Duration::from_millis(4_999));
        let second = active_display_snapshot_with(
            &cache,
            ACTIVE_DISPLAY_CACHE_TTL,
            || clock.get(),
            || {
                fetches.set(fetches.get() + 1);
                Some((2, vec![candidate(2)]))
            },
        )
        .unwrap();
        assert_eq!(second, (1, vec![candidate(1)]));
        assert_eq!(fetches.get(), 2);

        // Expiry at 5 s forces refetch without manual invalidation.
        clock.set(t0 + ACTIVE_DISPLAY_CACHE_TTL);
        let expired = active_display_snapshot_with(
            &cache,
            ACTIVE_DISPLAY_CACHE_TTL,
            || clock.get(),
            || {
                fetches.set(fetches.get() + 1);
                Some((1, vec![candidate(1)]))
            },
        )
        .unwrap();
        assert_eq!(expired, (1, vec![candidate(1)]));
        assert_eq!(fetches.get(), 3);

        // Invalidation immediately forces refetch on next read.
        cache.lock().unwrap().invalidate();
        let third = active_display_snapshot_with(
            &cache,
            ACTIVE_DISPLAY_CACHE_TTL,
            || clock.get(),
            || {
                fetches.set(fetches.get() + 1);
                Some((2, vec![candidate(2)]))
            },
        )
        .unwrap();
        assert_eq!(third, (2, vec![candidate(2)]));
        assert_eq!(fetches.get(), 4);

        // Mid-flight invalidation during fetch prevents storing a stale snapshot.
        let stale = active_display_snapshot_with(
            &cache,
            ACTIVE_DISPLAY_CACHE_TTL,
            || clock.get() + Duration::from_secs(10),
            || {
                fetches.set(fetches.get() + 1);
                cache.lock().unwrap().invalidate();
                Some((3, vec![candidate(3)]))
            },
        )
        .unwrap();
        assert_eq!(stale, (3, vec![candidate(3)]));
        assert!(cache.lock().unwrap().entry.is_none());

        // Reconfiguration callback safely invalidates the global cache.
        {
            let mut global = lock_active_display_cache(active_display_cache());
            global.entry = Some(ActiveDisplaySnapshot {
                fetched_at: t0,
                main_display_id: 1,
                candidates: vec![candidate(1)],
            });
        }
        // SAFETY: passing null user_info matches our registered callback contract.
        unsafe { display_reconfiguration_callback(1, 0, std::ptr::null()) };
        assert!(lock_active_display_cache(active_display_cache())
            .entry
            .is_none());
    }
    #[test]
    fn shareable_content_cache_ttl_and_invalidation() {
        use std::sync::atomic::AtomicUsize;

        let t0 = Instant::now();
        let clock = Arc::new(Mutex::new(t0));
        let now = {
            let clock = Arc::clone(&clock);
            move || *clock.lock().unwrap()
        };
        let never_cancelled = AtomicBool::new(false);
        let gate = open_gate();
        let cache: ShareableContentCache<u32> =
            ShareableContentCache::new(Arc::clone(&gate), SHAREABLE_CONTENT_CACHE_TTL);
        let fetches = Arc::new(AtomicUsize::new(0));

        // Cache starts empty and populates lazily on first fetch; hits at 14,999 ms.
        assert!(cache.is_empty());
        let first = {
            let fetches = Arc::clone(&fetches);
            cache
                .get_or_fetch_with(
                    "test-sc-1",
                    || None,
                    &never_cancelled,
                    now.clone(),
                    wait_for_shareable_content_flight,
                    move || {
                        fetches.fetch_add(1, Ordering::SeqCst);
                        Ok(Arc::new(101))
                    },
                )
                .unwrap()
        };
        assert_eq!(*first.content, 101);
        assert!(!first.reused);
        assert_eq!(fetches.load(Ordering::SeqCst), 1);

        *clock.lock().unwrap() = t0 + Duration::from_millis(14_999);
        let second = cache
            .get_or_fetch_with(
                "test-sc-hit",
                || None,
                &never_cancelled,
                now.clone(),
                wait_for_shareable_content_flight,
                || panic!("cache hit must not refetch"),
            )
            .unwrap();
        assert!(Arc::ptr_eq(&first.content, &second.content));
        assert!(second.reused);

        // At exact 15 s TTL, entry expires and refetches.
        *clock.lock().unwrap() = t0 + SHAREABLE_CONTENT_CACHE_TTL;
        let third = {
            let fetches = Arc::clone(&fetches);
            cache
                .get_or_fetch_with(
                    "test-sc-expire",
                    || None,
                    &never_cancelled,
                    now.clone(),
                    wait_for_shareable_content_flight,
                    move || {
                        fetches.fetch_add(1, Ordering::SeqCst);
                        Ok(Arc::new(202))
                    },
                )
                .unwrap()
        };
        assert_eq!(*third.content, 202);
        assert!(!third.reused);
        assert_eq!(fetches.load(Ordering::SeqCst), 2);

        // Pointer-checked invalidation ignores stale Arc and removes current Arc.
        assert!(!cache.invalidate_if_ptr_eq(&first.content));
        assert!(!cache.is_empty());
        assert!(cache.invalidate_if_ptr_eq(&third.content));
        assert!(cache.is_empty());

        // Failed fetch is never cached and maps to NativeWorkerError::Failed -> Error.
        let err = cache
            .get_or_fetch_with(
                "test-sc-err",
                || None,
                &never_cancelled,
                now.clone(),
                wait_for_shareable_content_flight,
                || Err("permission denied".into()),
            )
            .err()
            .expect("error propagated");
        assert!(
            matches!(&err, ShareableContentError::Failed(msg) if msg.contains("permission denied"))
        );
        let failed_worker = NativeWorkerError::from_anyhow(anyhow::Error::new(err));
        assert!(matches!(failed_worker, NativeWorkerError::Failed(_)));
        assert_eq!(
            map_sck_worker_error(7, failed_worker).outcome,
            CaptureAttemptOutcome::Error
        );
        assert!(cache.is_empty());

        // Expired deadline returns ShareableContentError::TimedOut and maps to
        // NativeWorkerError::TimedOut -> CaptureAttemptOutcome::Timeout even
        // when wrapped with anyhow context or returned from run_bounded_worker_with_cancel.
        let past = *clock.lock().unwrap();
        let err = cache
            .get_or_fetch_with(
                "test-sc-deadline",
                || Some(past),
                &never_cancelled,
                now,
                wait_for_shareable_content_flight,
                || panic!("expired deadline must not spawn fetch"),
            )
            .err()
            .expect("deadline error");
        assert!(matches!(err, ShareableContentError::TimedOut(_)));
        let wrapped = anyhow::Error::new(err.clone()).context("rebuild failed");
        let worker_err = NativeWorkerError::from_anyhow(wrapped);
        assert!(matches!(worker_err, NativeWorkerError::TimedOut(_)));
        assert_eq!(
            map_sck_worker_error(7, worker_err).outcome,
            CaptureAttemptOutcome::Timeout
        );
        let worker_gate = open_gate();
        let bounded_err = run_bounded_worker_with_cancel(
            &worker_gate,
            "test-sc-bounded-to",
            "ScreenCaptureKit",
            Duration::from_secs(5),
            move |_| -> anyhow::Result<()> { Err(anyhow::Error::new(err)) },
        )
        .unwrap_err();
        assert!(matches!(bounded_err, NativeWorkerError::TimedOut(_)));
        assert_eq!(
            map_sck_worker_error(7, bounded_err).outcome,
            CaptureAttemptOutcome::Timeout
        );

        // Global display reconfiguration callback clears the global snapshot cache.
        {
            let mut global = lock_shareable_content_state(&shareable_content_cache().state);
            let before = global.generation;
            drop(global);
            trigger_display_reconfiguration_for_test();
            global = lock_shareable_content_state(&shareable_content_cache().state);
            assert!(global.generation.wrapping_sub(before) >= 1);
        }

        wait_until_gate_open(&gate);
    }

    #[test]
    fn shareable_content_cache_coalesces_concurrent_waiters() {
        use std::sync::atomic::AtomicUsize;

        let t0 = Instant::now();
        let clock = Arc::new(Mutex::new(t0));
        let now = {
            let clock = Arc::clone(&clock);
            move || *clock.lock().unwrap()
        };
        let gate = open_gate();
        let cache = Arc::new(ShareableContentCache::new(
            Arc::clone(&gate),
            SHAREABLE_CONTENT_CACHE_TTL,
        ));
        let fetches = Arc::new(AtomicUsize::new(0));
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();

        let leader = {
            let cache = Arc::clone(&cache);
            let now = now.clone();
            let fetches = Arc::clone(&fetches);
            std::thread::spawn(move || {
                let cancelled = AtomicBool::new(false);
                cache
                    .get_or_fetch_with(
                        "test-sc-leader",
                        || None,
                        &cancelled,
                        now,
                        wait_for_shareable_content_flight,
                        move || {
                            fetches.fetch_add(1, Ordering::SeqCst);
                            entered_tx.send(()).unwrap();
                            release_rx.recv().unwrap();
                            Ok(Arc::new(777u32))
                        },
                    )
                    .unwrap()
            })
        };
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        // Two concurrent callers join the same in-flight fetch deterministically.
        let (joined_tx, joined_rx) = mpsc::channel();
        let mut handles = Vec::new();
        for _ in 0..2 {
            let cache = Arc::clone(&cache);
            let now = now.clone();
            let joined_tx = joined_tx.clone();
            handles.push(std::thread::spawn(move || {
                let cancelled = AtomicBool::new(false);
                cache
                    .get_or_fetch_with(
                        "test-sc-join",
                        || None,
                        &cancelled,
                        now,
                        move |flight, deadline, cancelled| {
                            joined_tx.send(()).unwrap();
                            wait_for_shareable_content_flight(flight, deadline, cancelled)
                        },
                        || panic!("joined caller must not spawn a second fetch"),
                    )
                    .unwrap()
            }));
        }
        joined_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        joined_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        release_tx.send(()).unwrap();
        let first = leader.join().unwrap();
        let a = handles.pop().unwrap().join().unwrap();
        let b = handles.pop().unwrap().join().unwrap();
        assert_eq!(*first.content, 777);
        assert!(!first.reused);
        assert!(a.reused);
        assert!(b.reused);
        assert!(Arc::ptr_eq(&first.content, &a.content));
        assert!(Arc::ptr_eq(&first.content, &b.content));
        assert_eq!(fetches.load(Ordering::SeqCst), 1);
        wait_until_gate_open(&gate);
    }

    #[test]
    fn shareable_content_cache_invalidation_detach_cancel_stall_and_unlocked_drop() {
        let t0 = Instant::now();
        let clock = Arc::new(Mutex::new(t0));
        let now = {
            let clock = Arc::clone(&clock);
            move || *clock.lock().unwrap()
        };
        let never_cancelled = AtomicBool::new(false);
        let gate = open_gate();
        let cache = Arc::new(ShareableContentCache::new(
            Arc::clone(&gate),
            SHAREABLE_CONTENT_CACHE_TTL,
        ));

        // 1. Mid-flight invalidate() detaches `in_flight` so a new caller fails
        //    fast with Busy instead of blocking on the discarded flight, while
        //    the gate still blocks duplicate RPCs and the old result is never cached.
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let old_caller = {
            let cache = Arc::clone(&cache);
            let now = now.clone();
            std::thread::spawn(move || {
                let cancelled = AtomicBool::new(false);
                cache.get_or_fetch_with(
                    "test-sc-stale",
                    || None,
                    &cancelled,
                    now,
                    wait_for_shareable_content_flight,
                    move || {
                        entered_tx.send(()).unwrap();
                        release_rx.recv().unwrap();
                        Ok(Arc::new(1u32))
                    },
                )
            })
        };
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        cache.invalidate();
        assert!(lock_shareable_content_state(&cache.state)
            .in_flight
            .is_none());

        let busy = cache
            .get_or_fetch_with(
                "test-sc-busy-after-invalidate",
                || Some(t0 + Duration::from_secs(5)),
                &never_cancelled,
                now.clone(),
                |_flight, _deadline, _cancelled| {
                    panic!("new caller must not wait on invalidated flight")
                },
                || panic!("gate must prevent duplicate RPC while old flight is stuck"),
            )
            .err()
            .expect("busy error");
        assert!(matches!(busy, ShareableContentError::Busy(_)));
        let busy_worker = NativeWorkerError::from_anyhow(anyhow::Error::new(busy));
        assert!(matches!(busy_worker, NativeWorkerError::Busy(_)));
        assert_eq!(
            map_sck_worker_error(9, busy_worker).outcome,
            CaptureAttemptOutcome::Busy
        );

        release_tx.send(()).unwrap();
        let _ = old_caller.join().unwrap();
        wait_until_gate_open(&gate);
        assert!(
            cache.is_empty(),
            "invalidated flight must not populate cache"
        );

        let fresh = cache
            .get_or_fetch_with(
                "test-sc-fresh",
                || None,
                &never_cancelled,
                now.clone(),
                wait_for_shareable_content_flight,
                || Ok(Arc::new(2u32)),
            )
            .unwrap();
        assert_eq!(*fresh.content, 2);
        assert!(!fresh.reused);
        wait_until_gate_open(&gate);

        // 2. Setting `cancelled` wakes wait_for_shareable_content_flight promptly
        //    even under a long deadline, without marking the gate stalled.
        cache.invalidate();
        let (cancel_entered_tx, cancel_entered_rx) = mpsc::channel();
        let (cancel_release_tx, cancel_release_rx) = mpsc::channel::<()>();
        let (cancel_waiting_tx, cancel_waiting_rx) = mpsc::channel();
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let cancel_caller = {
            let cache = Arc::clone(&cache);
            let cancel_flag = Arc::clone(&cancel_flag);
            std::thread::spawn(move || {
                cache.get_or_fetch_with(
                    "test-sc-cancel",
                    {
                        let limit = Instant::now() + Duration::from_secs(30);
                        move || Some(limit)
                    },
                    &cancel_flag,
                    Instant::now,
                    move |flight, deadline, cancelled| {
                        cancel_waiting_tx.send(()).unwrap();
                        wait_for_shareable_content_flight(flight, deadline, cancelled)
                    },
                    move || {
                        cancel_entered_tx.send(()).unwrap();
                        cancel_release_rx.recv().unwrap();
                        Ok(Arc::new(3u32))
                    },
                )
            })
        };
        cancel_entered_rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        cancel_waiting_rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        let cancel_started = Instant::now();
        cancel_flag.store(true, Ordering::Release);
        let cancel_res = cancel_caller.join().unwrap();
        assert!(
            cancel_started.elapsed() < Duration::from_secs(2),
            "cancelled waiter must exit promptly instead of waiting for deadline"
        );
        assert!(matches!(
            cancel_res,
            Err(ShareableContentError::TimedOut(_))
        ));
        assert_eq!(
            gate.try_acquire_for(0).unwrap_err(),
            Refusal::Busy {
                target: 0,
                stalled: None
            }
        );
        cancel_release_tx.send(()).unwrap();
        wait_until_gate_open(&gate);

        // Pre-cancelled caller returns TimedOut without spawning.
        cache.invalidate();
        let pre_cancelled = AtomicBool::new(true);
        let pre_err = cache
            .get_or_fetch_with(
                "test-sc-precancel",
                || Some(t0 + Duration::from_secs(5)),
                &pre_cancelled,
                now.clone(),
                |_flight, _deadline, _cancelled| panic!("must not wait when cancelled"),
                || panic!("must not spawn when cancelled"),
            )
            .err()
            .expect("cancelled error");
        assert!(matches!(pre_err, ShareableContentError::TimedOut(_)));

        // 3. Deadline expiry expires the flight on SHAREABLE_CONTENT_GATE so
        //    the gate is marked Stalled and subsequent retries fail fast.
        cache.invalidate();
        let (hang_entered_tx, hang_entered_rx) = mpsc::channel();
        let (hang_release_tx, hang_release_rx) = mpsc::channel::<()>();
        let timed_out = cache
            .get_or_fetch_with(
                "test-sc-hang",
                || Some(t0 + Duration::from_secs(5)),
                &never_cancelled,
                now.clone(),
                move |_flight, _deadline, _cancelled| {
                    hang_entered_rx
                        .recv_timeout(Duration::from_secs(5))
                        .unwrap();
                    ShareableContentWait::TimedOut
                },
                move || {
                    hang_entered_tx.send(()).unwrap();
                    hang_release_rx.recv().unwrap();
                    Ok(Arc::new(4u32))
                },
            )
            .err()
            .expect("timeout error");
        assert!(matches!(timed_out, ShareableContentError::TimedOut(_)));
        let timeout_worker = NativeWorkerError::from_anyhow(anyhow::Error::new(timed_out));
        assert!(matches!(timeout_worker, NativeWorkerError::TimedOut(_)));
        assert_eq!(
            map_sck_worker_error(9, timeout_worker).outcome,
            CaptureAttemptOutcome::Timeout
        );
        assert!(matches!(
            gate.try_acquire_for(0),
            Err(Refusal::Busy {
                stalled: Some(_),
                ..
            })
        ));
        assert!(lock_shareable_content_state(&cache.state)
            .in_flight
            .is_none());

        let stalled = cache
            .get_or_fetch_with(
                "test-sc-stalled-retry",
                || Some(t0 + Duration::from_secs(10)),
                &never_cancelled,
                now.clone(),
                |_flight, _deadline, _cancelled| {
                    panic!("stalled gate must fail fast without waiting")
                },
                || panic!("stalled gate must not spawn a duplicate fetch"),
            )
            .err()
            .expect("stalled error");
        assert!(matches!(stalled, ShareableContentError::Stalled(_)));
        let stalled_worker = NativeWorkerError::from_anyhow(anyhow::Error::new(stalled));
        assert!(matches!(stalled_worker, NativeWorkerError::Stalled(_)));
        assert_eq!(
            map_sck_worker_error(9, stalled_worker).outcome,
            CaptureAttemptOutcome::Stalled
        );
        hang_release_tx.send(()).unwrap();
        wait_until_gate_open(&gate);

        // 4. A fetch that took >= TTL is not stored when it finally completes.
        cache.invalidate();
        let clock_slow = Arc::clone(&clock);
        let slow_res = cache
            .get_or_fetch_with(
                "test-sc-slow-complete",
                || None,
                &never_cancelled,
                now,
                wait_for_shareable_content_flight,
                move || {
                    *clock_slow.lock().unwrap() = t0 + SHAREABLE_CONTENT_CACHE_TTL;
                    Ok(Arc::new(5u32))
                },
            )
            .unwrap();
        assert_eq!(*slow_res.content, 5);
        wait_until_gate_open(&gate);
        assert!(cache.is_empty());

        // 5. Evicted snapshots are dropped outside the cache mutex.
        struct DropCheck {
            state: std::sync::Weak<Mutex<ShareableContentState<DropCheck>>>,
            dropped_unlocked: Arc<AtomicBool>,
        }
        impl Drop for DropCheck {
            fn drop(&mut self) {
                let state = self
                    .state
                    .upgrade()
                    .expect("cache state must stay alive during invalidation");
                assert!(
                    state.try_lock().is_ok(),
                    "snapshot must be dropped outside the cache mutex"
                );
                self.dropped_unlocked.store(true, Ordering::SeqCst);
            }
        }
        let drop_gate = open_gate();
        let drop_cache: ShareableContentCache<DropCheck> =
            ShareableContentCache::new(Arc::clone(&drop_gate), SHAREABLE_CONTENT_CACHE_TTL);
        let dropped_unlocked = Arc::new(AtomicBool::new(false));
        let state_ref = Arc::downgrade(&drop_cache.state);
        let flag_ref = Arc::clone(&dropped_unlocked);
        let held = drop_cache
            .get_or_fetch("test-sc-drop", None, &never_cancelled, move || {
                Ok(Arc::new(DropCheck {
                    state: state_ref,
                    dropped_unlocked: flag_ref,
                }))
            })
            .unwrap();
        drop(held);
        drop_cache.invalidate();
        assert!(dropped_unlocked.load(Ordering::SeqCst));
        wait_until_gate_open(&drop_gate);
    }

    #[test]
    fn resolve_shareable_window_invalidates_reused_snapshot_on_miss_or_mismatch() {
        let visible = test_window_identity(true, 0, 800.0);

        // Cached snapshot missing target window -> invalidate -> fresh VisibleNonDesktop finds it (no All).
        let stale = Arc::new(vec![(1u32, true)]);
        let fresh = Arc::new(vec![(1u32, true), (2u32, true)]);
        let invalidations = Cell::new(0u32);
        let visible_calls = Cell::new(0u32);
        let all_calls = Cell::new(0u32);
        let outcome = resolve_shareable_window_with(
            visible,
            true,
            || true,
            || {
                let n = visible_calls.get();
                visible_calls.set(n + 1);
                Ok(if n == 0 {
                    ShareableContentLookup {
                        content: Arc::clone(&stale),
                        reused: true,
                    }
                } else {
                    ShareableContentLookup {
                        content: Arc::clone(&fresh),
                        reused: false,
                    }
                })
            },
            || {
                all_calls.set(all_calls.get() + 1);
                Ok(vec![])
            },
            |evicted, force_all| {
                assert!(Arc::ptr_eq(evicted, &stale));
                assert!(!force_all);
                invalidations.set(invalidations.get() + 1);
            },
            |list, _| match list.iter().find(|&&(id, _)| id == 2) {
                Some(&(_, true)) => Ok(ShareableWindowMatch::Ready(2)),
                Some(&(_, false)) => Ok(ShareableWindowMatch::IdentityMismatch),
                None => Ok(ShareableWindowMatch::Missing),
            },
        )
        .unwrap();
        assert!(matches!(outcome, ShareableWindowMatch::Ready(2)));
        assert_eq!(invalidations.get(), 1);
        assert_eq!(visible_calls.get(), 2);
        assert_eq!(all_calls.get(), 0);

        // Cached snapshot with stale identity -> invalidate -> fresh fetch still mismatches -> fail closed (no All).
        let stale_bad = Arc::new(vec![(2u32, false)]);
        let fresh_bad = Arc::new(vec![(2u32, false)]);
        let invalidations = Cell::new(0u32);
        let visible_calls = Cell::new(0u32);
        let all_calls = Cell::new(0u32);
        let outcome = resolve_shareable_window_with(
            visible,
            true,
            || true,
            || {
                let n = visible_calls.get();
                visible_calls.set(n + 1);
                Ok(if n == 0 {
                    ShareableContentLookup {
                        content: Arc::clone(&stale_bad),
                        reused: true,
                    }
                } else {
                    ShareableContentLookup {
                        content: Arc::clone(&fresh_bad),
                        reused: false,
                    }
                })
            },
            || {
                all_calls.set(all_calls.get() + 1);
                Ok(vec![(2u32, true)])
            },
            |_, _| invalidations.set(invalidations.get() + 1),
            |list, _| match list.iter().find(|&&(id, _)| id == 2) {
                Some(&(_, true)) => Ok(ShareableWindowMatch::Ready(2)),
                Some(&(_, false)) => Ok(ShareableWindowMatch::IdentityMismatch),
                None => Ok(ShareableWindowMatch::Missing),
            },
        )
        .unwrap();
        assert!(matches!(outcome, ShareableWindowMatch::IdentityMismatch));
        assert_eq!(invalidations.get(), 1);
        assert_eq!(visible_calls.get(), 2);
        assert_eq!(all_calls.get(), 0);

        // Cached snapshot missing target window with exhausted budget -> still invalidates, skips fresh fetch.
        let invalidations = Cell::new(0u32);
        let visible_calls = Cell::new(0u32);
        let outcome = resolve_shareable_window_with(
            visible,
            true,
            || false,
            || {
                visible_calls.set(visible_calls.get() + 1);
                Ok(ShareableContentLookup {
                    content: Arc::clone(&stale),
                    reused: true,
                })
            },
            || Ok(vec![(2u32, true)]),
            |_, _| invalidations.set(invalidations.get() + 1),
            |list, _| {
                Ok(if list.iter().any(|&(id, _)| id == 2) {
                    ShareableWindowMatch::Ready(2)
                } else {
                    ShareableWindowMatch::Missing
                })
            },
        )
        .unwrap();
        assert!(matches!(outcome, ShareableWindowMatch::Missing));
        assert_eq!(invalidations.get(), 1);
        assert_eq!(visible_calls.get(), 1);

        // Cached snapshot replaced concurrently with another reused snapshot still misses -> forces full invalidation once.
        let mid = Arc::new(vec![(1u32, true)]);
        let force_flags = std::cell::RefCell::new(Vec::new());
        let visible_calls = Cell::new(0u32);
        let outcome = resolve_shareable_window_with(
            visible,
            true,
            || true,
            || {
                let n = visible_calls.get();
                visible_calls.set(n + 1);
                Ok(match n {
                    0 => ShareableContentLookup {
                        content: Arc::clone(&stale),
                        reused: true,
                    },
                    1 => ShareableContentLookup {
                        content: Arc::clone(&mid),
                        reused: true,
                    },
                    _ => ShareableContentLookup {
                        content: Arc::clone(&fresh),
                        reused: false,
                    },
                })
            },
            || Ok(vec![]),
            |_, force_all| force_flags.borrow_mut().push(force_all),
            |list, _| {
                Ok(if list.iter().any(|&(id, _)| id == 2) {
                    ShareableWindowMatch::Ready(2)
                } else {
                    ShareableWindowMatch::Missing
                })
            },
        )
        .unwrap();
        assert!(matches!(outcome, ShareableWindowMatch::Ready(2)));
        assert_eq!(*force_flags.borrow(), vec![false, true]);
    }

    #[test]
    fn on_space_capture_falls_back_after_late_sck_error_and_checks_skip_guard() {
        let t0 = Instant::now();
        let deadline = t0 + Duration::from_millis(5_000);

        // Late non-timeout failure still falls back to SkyLight within remaining budget.
        let clock = Cell::new(t0);
        let sck_gate = open_gate();
        let sky_gate = open_gate();
        let sck_rel = Cell::new(None);
        let sky_rel = Cell::new(None);
        let step = Cell::new(0u32);
        let outcome = capture_on_space_with(
            105,
            true,
            deadline,
            || clock.get(),
            |_| {
                let s = step.get();
                step.set(s + 1);
                match s {
                    0 => {
                        clock.set(t0 + Duration::from_millis(3_200));
                        RaceWait::Event(RaceEvent::Sck(Err(backend_err("capture failed"))))
                    }
                    1 => {
                        clock.set(t0 + Duration::from_millis(3_500));
                        RaceWait::Event(RaceEvent::Skylight(Ok(CapturedWindow::unverified(png(
                            b"sky-fallback".to_vec(),
                        )))))
                    }
                    other => panic!("unexpected step {other}"),
                }
            },
            |_, _| {
                let (flight, rel, _) = spawn_blocked_flight(&sck_gate, "test-sck-late-err");
                sck_rel.set(Some(rel));
                Ok(SckFlight::Gate(flight))
            },
            |_, _| Err(backend_err("shell disabled")),
            |_, _| {
                let (flight, rel, _) = spawn_blocked_flight(&sky_gate, "test-sky-fallback");
                sky_rel.set(Some(rel));
                Ok(flight)
            },
        );
        assert_eq!(outcome.backend, Some(CaptureBackend::Skylight));
        assert!(!outcome.timed_out);
        sck_rel.take().unwrap().send(()).unwrap();
        sky_rel.take().unwrap().send(()).unwrap();
        wait_until_gate_open(&sck_gate);
        wait_until_gate_open(&sky_gate);

        // 6. Cancellation or expired deadline after plan build skips SCScreenshotManager
        //    while leaving the newly cached WindowCapturePlan intact.
        let cancelled = AtomicBool::new(false);
        assert!(!should_skip_sck_capture(
            &cancelled,
            deadline,
            t0 + Duration::from_millis(4_999)
        ));
        assert!(should_skip_sck_capture(&cancelled, deadline, deadline));
        cancelled.store(true, Ordering::Release);
        assert!(should_skip_sck_capture(
            &cancelled,
            deadline,
            t0 + Duration::from_millis(100)
        ));
    }

    fn wait_until_coordinator_idle<T: Send + Sync + 'static>(
        gate: &SingleFlight,
        coordinator: &WindowCaptureCoordinator<T>,
    ) {
        let end = Instant::now() + Duration::from_secs(5);
        while (gate.is_in_flight() || coordinator.in_flight_count() > 0) && Instant::now() < end {
            std::thread::yield_now();
        }
        assert!(!gate.is_in_flight(), "gate did not reopen");
        assert_eq!(coordinator.in_flight_count(), 0, "flight entry leaked");
        assert_eq!(coordinator.total_waiter_count(), 0, "waiter entry leaked");
    }

    #[test]
    fn sck_start_stalled_and_timeout_skip_fallbacks_while_error_falls_back() {
        let t0 = Instant::now();
        let deadline = t0 + Duration::from_millis(5_000);

        for (outcome_kind, shell_disabled, expected_shell_outcome) in [
            (
                CaptureAttemptOutcome::Stalled,
                false,
                CaptureAttemptOutcome::SkippedBudget,
            ),
            (
                CaptureAttemptOutcome::Stalled,
                true,
                CaptureAttemptOutcome::Disabled,
            ),
            (
                CaptureAttemptOutcome::Timeout,
                false,
                CaptureAttemptOutcome::SkippedBudget,
            ),
            (
                CaptureAttemptOutcome::Timeout,
                true,
                CaptureAttemptOutcome::Disabled,
            ),
        ] {
            let clock = Cell::new(t0);
            let shell_calls = Cell::new(0u32);
            let sky_calls = Cell::new(0u32);
            let outcome = capture_on_space_with(
                10,
                shell_disabled,
                deadline,
                || clock.get(),
                |_| panic!("must not wait when start_sck fails fast"),
                |_, _| {
                    Err(BackendAttemptError {
                        outcome: outcome_kind,
                        error: anyhow::anyhow!("sck unavailable"),
                    })
                },
                |_, _| {
                    shell_calls.set(shell_calls.get() + 1);
                    Err(backend_err("shell must not run"))
                },
                |_, _| {
                    sky_calls.set(sky_calls.get() + 1);
                    Err(backend_err("skylight must not run"))
                },
            );
            assert!(outcome.result.is_err());
            assert!(outcome.timed_out);
            assert_eq!(outcome.backend, None);
            assert_eq!(shell_calls.get(), 0);
            assert_eq!(sky_calls.get(), 0);
            assert_eq!(outcome.attempts.len(), 3);
            assert_eq!(outcome.attempts[0].outcome, outcome_kind);
            assert_eq!(outcome.attempts[1].outcome, expected_shell_outcome);
            assert_eq!(
                outcome.attempts[2].outcome,
                CaptureAttemptOutcome::SkippedBudget
            );
            assert_eq!(
                outcome.attempts[2].detail.as_deref(),
                Some("skipped SkyLight after ScreenCaptureKit timeout or stall")
            );
        }

        // An in-flight SCK worker returning `Stalled` (for example from a
        // stalled shareable-content gate) also skips both fallbacks.
        let clock = Cell::new(t0);
        let sck_gate = open_gate();
        let sck_rel = Cell::new(None);
        let shell_calls = Cell::new(0u32);
        let sky_calls = Cell::new(0u32);
        let outcome = capture_on_space_with(
            11,
            false,
            deadline,
            || clock.get(),
            |_| {
                clock.set(t0 + Duration::from_millis(25));
                RaceWait::Event(RaceEvent::Sck(Err(BackendAttemptError {
                    outcome: CaptureAttemptOutcome::Stalled,
                    error: anyhow::anyhow!("shareable content worker stalled"),
                })))
            },
            |_, _| {
                let (flight, rel, _) = spawn_blocked_flight(&sck_gate, "test-sck-event-stalled");
                sck_rel.set(Some(rel));
                Ok(SckFlight::Gate(flight))
            },
            |_, _| {
                shell_calls.set(shell_calls.get() + 1);
                Err(backend_err("shell must not run"))
            },
            |_, _| {
                sky_calls.set(sky_calls.get() + 1);
                Err(backend_err("skylight must not run"))
            },
        );
        assert!(outcome.result.is_err());
        assert!(outcome.timed_out);
        assert_eq!(shell_calls.get(), 0);
        assert_eq!(sky_calls.get(), 0);
        assert_eq!(outcome.attempts[0].outcome, CaptureAttemptOutcome::Stalled);
        assert_eq!(
            outcome.attempts[1].outcome,
            CaptureAttemptOutcome::SkippedBudget
        );
        assert_eq!(
            outcome.attempts[2].outcome,
            CaptureAttemptOutcome::SkippedBudget
        );
        sck_rel.take().unwrap().send(()).unwrap();
        wait_until_gate_open(&sck_gate);

        // Non-timeout, non-stall `start_sck` failure still runs `screencapture`
        // and then SkyLight.
        let clock = Cell::new(t0);
        let sky_gate = open_gate();
        let sky_rel = Cell::new(None);
        let shell_calls = Cell::new(0u32);
        let sky_calls = Cell::new(0u32);
        let outcome = capture_on_space_with(
            12,
            false,
            deadline,
            || clock.get(),
            |_| {
                clock.set(t0 + Duration::from_millis(80));
                RaceWait::Event(RaceEvent::Skylight(Ok(CapturedWindow::unverified(png(
                    b"sky-ok".to_vec(),
                )))))
            },
            |_, _| Err(backend_err("permission denied")),
            |_, _| {
                shell_calls.set(shell_calls.get() + 1);
                clock.set(t0 + Duration::from_millis(40));
                Err(backend_err("shell failed"))
            },
            |_, _| {
                sky_calls.set(sky_calls.get() + 1);
                let (flight, rel, _) = spawn_blocked_flight(&sky_gate, "test-sky-after-start-err");
                sky_rel.set(Some(rel));
                Ok(flight)
            },
        );
        assert_eq!(outcome.result.unwrap(), png(b"sky-ok".to_vec()));
        assert_eq!(outcome.backend, Some(CaptureBackend::Skylight));
        assert_eq!(shell_calls.get(), 1);
        assert_eq!(sky_calls.get(), 1);
        sky_rel.take().unwrap().send(()).unwrap();
        wait_until_gate_open(&sky_gate);
    }

    #[test]
    fn should_skip_sck_capture_with_waiters_respects_active_waiters() {
        let t0 = Instant::now();
        let deadline = t0 + Duration::from_secs(5);
        let cancelled = AtomicBool::new(true);
        let waiters = AtomicUsize::new(0);
        // When `waiters == 0` and `cancelled == true`, `deadline()` must not be
        // evaluated at all (verifying `waiters` -> `cancelled` -> `deadline`).
        assert!(should_skip_sck_capture_with_waiters(
            &cancelled,
            &waiters,
            || panic!("deadline must not be loaded before cancelled when waiters == 0"),
            t0 + Duration::from_secs(1)
        ));
        waiters.store(1, Ordering::Release);
        let deadline_calls = Cell::new(0u32);
        assert!(!should_skip_sck_capture_with_waiters(
            &cancelled,
            &waiters,
            || {
                deadline_calls.set(deadline_calls.get() + 1);
                deadline
            },
            t0 + Duration::from_secs(1)
        ));
        assert_eq!(deadline_calls.get(), 1);
        cancelled.store(false, Ordering::Release);
        assert!(should_skip_sck_capture_with_waiters(
            &cancelled,
            &waiters,
            || deadline,
            deadline
        ));
        waiters.store(0, Ordering::Release);
        assert!(!should_skip_sck_capture_with_waiters(
            &cancelled,
            &waiters,
            || deadline,
            t0 + Duration::from_secs(1)
        ));
        assert!(should_skip_sck_capture_with_waiters(
            &cancelled,
            &waiters,
            || deadline,
            deadline
        ));
    }

    #[test]
    fn window_capture_coordinator_coalesces_concurrent_same_key_callers_and_has_zero_ttl() {
        let gate = open_gate();
        let coordinator = WindowCaptureCoordinator::<Vec<u8>>::new(Arc::clone(&gate));
        let spawns = Arc::new(AtomicUsize::new(0));
        let t0 = Instant::now();
        let deadline = t0 + Duration::from_secs(5);
        let key = WindowCaptureFlightKey {
            window_id: 10,
            max_dim: 0,
        };

        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<Vec<u8>>();
        let (a_tx, a_rx) = mpsc::channel();
        let spawns_a = Arc::clone(&spawns);
        let mut handle_a = coordinator
            .start_or_join_with(
                "test-wc-leader",
                key,
                None,
                deadline,
                t0,
                move |res| {
                    let _ = a_tx.send(res);
                },
                move |_| {
                    spawns_a.fetch_add(1, Ordering::AcqRel);
                    entered_tx.send(()).unwrap();
                    Ok(release_rx.recv().unwrap())
                },
            )
            .expect("leader starts");
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        let (b_tx, b_rx) = mpsc::channel();
        let spawns_b = Arc::clone(&spawns);
        let mut handle_b = coordinator
            .start_or_join_with(
                "test-wc-follower",
                key,
                None,
                deadline,
                t0 + Duration::from_millis(10),
                move |res| {
                    let _ = b_tx.send(res);
                },
                move |_| {
                    spawns_b.fetch_add(1, Ordering::AcqRel);
                    panic!("follower must coalesce instead of spawning");
                },
            )
            .expect("follower joins");

        assert_eq!(spawns.load(Ordering::Acquire), 1);
        assert_eq!(coordinator.in_flight_count(), 1);
        assert_eq!(coordinator.total_waiter_count(), 2);

        release_tx.send(b"frame-1".to_vec()).unwrap();
        let res_a = a_rx.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
        let res_b = b_rx.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
        handle_a.complete();
        handle_b.complete();
        assert_eq!(*res_a, b"frame-1");
        assert!(Arc::ptr_eq(&res_a, &res_b));
        wait_until_coordinator_idle(&gate, &coordinator);

        // Zero-TTL: once completed, nothing is retained and the next caller spawns.
        let (c_tx, c_rx) = mpsc::channel();
        let spawns_c = Arc::clone(&spawns);
        let mut handle_c = coordinator
            .start_or_join_with(
                "test-wc-next",
                key,
                None,
                deadline + Duration::from_secs(5),
                t0 + Duration::from_secs(1),
                move |res| {
                    let _ = c_tx.send(res);
                },
                move |_| {
                    spawns_c.fetch_add(1, Ordering::AcqRel);
                    Ok(b"frame-2".to_vec())
                },
            )
            .expect("next caller starts fresh flight");
        let res_c = c_rx.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
        handle_c.complete();
        assert_eq!(*res_c, b"frame-2");
        assert_eq!(Arc::strong_count(&res_c), 1);
        assert_eq!(spawns.load(Ordering::Acquire), 2);
        wait_until_coordinator_idle(&gate, &coordinator);
    }

    #[test]
    fn window_capture_coordinator_coalesces_retry_after_leader_timeout_and_extends_deadline() {
        let gate = open_gate();
        let coordinator = WindowCaptureCoordinator::<Vec<u8>>::new(Arc::clone(&gate));
        let spawns = Arc::new(AtomicUsize::new(0));
        let t0 = Instant::now();
        let deadline_a = t0 + Duration::from_secs(5);
        let deadline_b = t0 + Duration::from_millis(10_100);
        let key = WindowCaptureFlightKey {
            window_id: 10,
            max_dim: 0,
        };

        let (entered_tx, entered_rx) = mpsc::channel();
        let (probe_tx, probe_rx) = mpsc::channel::<Option<(Instant, mpsc::Sender<bool>)>>();
        let (a_tx, a_rx) = mpsc::channel();
        let spawns_a = Arc::clone(&spawns);
        let handle_a = coordinator
            .start_or_join_with(
                "test-wc-retry-leader",
                key,
                None,
                deadline_a,
                t0,
                move |res| {
                    let _ = a_tx.send(res);
                },
                move |control| {
                    spawns_a.fetch_add(1, Ordering::AcqRel);
                    entered_tx.send(()).unwrap();
                    while let Ok(Some((at, reply))) = probe_rx.recv() {
                        reply.send(control.should_skip(at)).unwrap();
                    }
                    Ok(b"recovered-frame".to_vec())
                },
            )
            .expect("leader starts");
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        let ask_skip = |at: Instant| -> bool {
            let (reply_tx, reply_rx) = mpsc::channel();
            probe_tx.send(Some((at, reply_tx))).unwrap();
            reply_rx.recv_timeout(Duration::from_secs(5)).unwrap()
        };

        assert!(!ask_skip(t0 + Duration::from_secs(1)));

        // Caller A times out -> gate marked stalled, no waiters, worker would skip.
        handle_a.expire();
        assert_eq!(coordinator.total_waiter_count(), 0);
        assert!(matches!(
            gate.try_acquire_for(10),
            Err(Refusal::Busy {
                stalled: Some(_),
                ..
            })
        ));
        assert!(ask_skip(t0 + Duration::from_secs(5)));

        // Caller B retries while the stalled worker is still running -> joins
        // without spawning, clears cancellation, and extends effective deadline.
        let (b_tx, b_rx) = mpsc::channel();
        let spawns_b = Arc::clone(&spawns);
        let mut handle_b = coordinator
            .start_or_join_with(
                "test-wc-retry-follower",
                key,
                None,
                deadline_b,
                t0 + Duration::from_millis(5_100),
                move |res| {
                    let _ = b_tx.send(res);
                },
                move |_| {
                    spawns_b.fetch_add(1, Ordering::AcqRel);
                    panic!("retry must attach to active flight");
                },
            )
            .expect("retry joins stalled worker");
        assert_eq!(spawns.load(Ordering::Acquire), 1);
        assert_eq!(coordinator.total_waiter_count(), 1);
        assert!(!ask_skip(t0 + Duration::from_millis(5_200)));

        // Finish worker -> sole remaining waiter B receives frame with no clone.
        probe_tx.send(None).unwrap();
        let frame_b = b_rx.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
        handle_b.complete();
        assert_eq!(*frame_b, b"recovered-frame");
        assert_eq!(Arc::strong_count(&frame_b), 1);
        assert!(matches!(
            a_rx.try_recv(),
            Err(mpsc::TryRecvError::Disconnected)
        ));
        wait_until_coordinator_idle(&gate, &coordinator);
    }

    #[test]
    fn window_capture_coordinator_isolates_different_keys_and_preflight_identities() {
        let gate = open_gate();
        let coordinator = WindowCaptureCoordinator::<u32>::new(Arc::clone(&gate));
        let spawns = Arc::new(AtomicUsize::new(0));
        let t0 = Instant::now();
        let deadline = t0 + Duration::from_secs(5);
        let desc_10 = test_window_description(10);
        let mut desc_10_resized = test_window_description(10);
        desc_10_resized.bounds.width = 960.0;
        let id_10 = PreflightWindowIdentity::from_description(10, Some(&desc_10));
        let id_10_resized = PreflightWindowIdentity::from_description(10, Some(&desc_10_resized));

        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let spawns_a = Arc::clone(&spawns);
        let handle_a = coordinator
            .start_or_join_with(
                "test-wc-iso",
                WindowCaptureFlightKey {
                    window_id: 10,
                    max_dim: 0,
                },
                id_10,
                deadline,
                t0,
                |_| {},
                move |_| {
                    spawns_a.fetch_add(1, Ordering::AcqRel);
                    entered_tx.send(()).unwrap();
                    let _ = release_rx.recv();
                    Ok(10)
                },
            )
            .expect("leader starts");
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        // While healthy and active, mismatched window_id / max_dim / preflight get Busy.
        for (window_id, max_dim, preflight) in
            [(11, 0, None), (10, 1024, id_10), (10, 0, id_10_resized)]
        {
            let err = coordinator
                .start_or_join_with(
                    "test-wc-mismatch",
                    WindowCaptureFlightKey { window_id, max_dim },
                    preflight,
                    deadline,
                    t0,
                    |_| panic!("mismatched caller must not be notified"),
                    |_| panic!("mismatched caller must not spawn"),
                )
                .err()
                .expect("mismatch must fail");
            assert_eq!(err.outcome, CaptureAttemptOutcome::Busy);
        }

        // Absent preflight must NOT wildcard-match an active `Some` preflight flight.
        let err_none = coordinator
            .start_or_join_with(
                "test-wc-none-preflight",
                WindowCaptureFlightKey {
                    window_id: 10,
                    max_dim: 0,
                },
                None,
                deadline,
                t0,
                |_| panic!("absent preflight must not join Some flight"),
                |_| panic!("must not spawn while gate held"),
            )
            .err()
            .expect("absent preflight must be refused");
        assert_eq!(err_none.outcome, CaptureAttemptOutcome::Busy);

        // Matching `(window_id, max_dim)` with exact matching preflight joins.
        let handle_same = coordinator
            .start_or_join_with(
                "test-wc-same-preflight",
                WindowCaptureFlightKey {
                    window_id: 10,
                    max_dim: 0,
                },
                id_10,
                deadline,
                t0,
                |_| {},
                |_| panic!("must join"),
            )
            .expect("matching preflight joins");
        assert_eq!(coordinator.total_waiter_count(), 2);

        // Once all waiters expire (stalled), mismatched callers get Stalled immediately.
        handle_a.expire();
        handle_same.expire();
        assert_eq!(coordinator.total_waiter_count(), 0);

        for (window_id, max_dim) in [(11, 0), (10, 512)] {
            let err = coordinator
                .start_or_join_with(
                    "test-wc-stalled-mismatch",
                    WindowCaptureFlightKey { window_id, max_dim },
                    None,
                    deadline + Duration::from_secs(5),
                    t0 + Duration::from_secs(5),
                    |_| panic!("must not be notified"),
                    |_| panic!("must not spawn"),
                )
                .err()
                .expect("stalled mismatch must fail");
            assert_eq!(err.outcome, CaptureAttemptOutcome::Stalled);
        }
        assert_eq!(spawns.load(Ordering::Acquire), 1);

        release_tx.send(()).unwrap();
        wait_until_coordinator_idle(&gate, &coordinator);
    }

    #[test]
    fn window_capture_coordinator_generation_bump_invalidates_joinability() {
        let gate = open_gate();
        let coordinator = WindowCaptureCoordinator::<u32>::new(Arc::clone(&gate));
        let spawns = Arc::new(AtomicUsize::new(0));
        let t0 = Instant::now();
        let key = WindowCaptureFlightKey {
            window_id: 10,
            max_dim: 0,
        };

        // Active flight: invalidation prevents new callers from joining while
        // still delivering the result to the already-attached leader.
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let (a_tx, a_rx) = mpsc::channel();
        let spawns_a = Arc::clone(&spawns);
        let mut handle_a = coordinator
            .start_or_join_with(
                "test-wc-gen-a",
                key,
                None,
                t0 + Duration::from_secs(5),
                t0,
                move |res| {
                    let _ = a_tx.send(res);
                },
                move |_| {
                    spawns_a.fetch_add(1, Ordering::AcqRel);
                    entered_tx.send(()).unwrap();
                    let _ = release_rx.recv();
                    Ok(1)
                },
            )
            .expect("leader a starts");
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        coordinator.invalidate();
        let err_b = coordinator
            .start_or_join_with(
                "test-wc-gen-b",
                key,
                None,
                t0 + Duration::from_secs(5),
                t0,
                |_| panic!("must not join invalidated flight"),
                |_| panic!("must not spawn while gate held"),
            )
            .err()
            .expect("post-invalidation caller refused");
        assert_eq!(err_b.outcome, CaptureAttemptOutcome::Busy);

        release_tx.send(()).unwrap();
        assert_eq!(
            *a_rx.recv_timeout(Duration::from_secs(5)).unwrap().unwrap(),
            1
        );
        handle_a.complete();
        wait_until_coordinator_idle(&gate, &coordinator);

        // Stalled flight: invalidation prevents joining and yields Stalled.
        let (entered2_tx, entered2_rx) = mpsc::channel();
        let (release2_tx, release2_rx) = mpsc::channel::<()>();
        let spawns_c = Arc::clone(&spawns);
        let handle_c = coordinator
            .start_or_join_with(
                "test-wc-gen-c",
                key,
                None,
                t0 + Duration::from_secs(5),
                t0,
                |_| {},
                move |_| {
                    spawns_c.fetch_add(1, Ordering::AcqRel);
                    entered2_tx.send(()).unwrap();
                    let _ = release2_rx.recv();
                    Ok(2)
                },
            )
            .expect("leader c starts");
        entered2_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        handle_c.expire();
        coordinator.invalidate();

        let err_d = coordinator
            .start_or_join_with(
                "test-wc-gen-d",
                key,
                None,
                t0 + Duration::from_secs(10),
                t0 + Duration::from_secs(5),
                |_| panic!("must not join invalidated stalled flight"),
                |_| panic!("must not spawn while stalled"),
            )
            .err()
            .expect("stalled invalidated caller refused");
        assert_eq!(err_d.outcome, CaptureAttemptOutcome::Stalled);
        assert_eq!(spawns.load(Ordering::Acquire), 2);

        release2_tx.send(()).unwrap();
        wait_until_coordinator_idle(&gate, &coordinator);

        let (e_tx, e_rx) = mpsc::channel();
        let spawns_e = Arc::clone(&spawns);
        let mut handle_e = coordinator
            .start_or_join_with(
                "test-wc-gen-e",
                key,
                None,
                t0 + Duration::from_secs(15),
                t0 + Duration::from_secs(6),
                move |res| {
                    let _ = e_tx.send(res);
                },
                move |_| {
                    spawns_e.fetch_add(1, Ordering::AcqRel);
                    Ok(3)
                },
            )
            .expect("fresh flight succeeds after invalidated flight exits");
        assert_eq!(
            *e_rx.recv_timeout(Duration::from_secs(5)).unwrap().unwrap(),
            3
        );
        handle_e.complete();
        assert_eq!(spawns.load(Ordering::Acquire), 3);
        wait_until_coordinator_idle(&gate, &coordinator);
    }

    #[test]
    fn window_capture_coordinator_waiter_expiry_isolation_and_cleanup() {
        let gate = open_gate();
        let coordinator = WindowCaptureCoordinator::<u32>::new(Arc::clone(&gate));
        let t0 = Instant::now();
        let key = WindowCaptureFlightKey {
            window_id: 20,
            max_dim: 640,
        };

        // Expired deadline at entry fails immediately without acquiring the gate.
        let expired_err = coordinator
            .start_or_join_with(
                "test-wc-expired",
                key,
                None,
                t0,
                t0,
                |_| panic!("must not register"),
                |_| panic!("must not spawn"),
            )
            .err()
            .expect("zero remaining budget must time out");
        assert_eq!(expired_err.outcome, CaptureAttemptOutcome::Timeout);
        assert!(!gate.is_in_flight());

        // Short-deadline follower B expiring must not cancel or stall leader A.
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let (a_tx, a_rx) = mpsc::channel();
        let (b_tx, b_rx) = mpsc::channel();
        let (flag_tx, flag_rx) = mpsc::channel();
        let mut handle_a = coordinator
            .start_or_join_with(
                "test-wc-iso-leader",
                key,
                None,
                t0 + Duration::from_secs(10),
                t0,
                move |res| {
                    let _ = a_tx.send(res);
                },
                move |control| {
                    entered_tx.send(()).unwrap();
                    let _ = release_rx.recv();
                    flag_tx
                        .send((
                            control.cancelled().load(Ordering::Acquire),
                            control.deadline().current(),
                        ))
                        .unwrap();
                    Ok(100)
                },
            )
            .expect("leader starts");
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        let handle_b = coordinator
            .start_or_join_with(
                "test-wc-iso-short-follower",
                key,
                None,
                t0 + Duration::from_secs(2),
                t0,
                move |res| {
                    let _ = b_tx.send(res);
                },
                |_| panic!("must join"),
            )
            .expect("follower joins");
        handle_b.expire();
        assert_eq!(coordinator.total_waiter_count(), 1);
        assert!(matches!(
            b_rx.try_recv(),
            Err(mpsc::TryRecvError::Disconnected)
        ));
        assert_eq!(
            gate.try_acquire_for(20).unwrap_err(),
            Refusal::Busy {
                target: 20,
                stalled: None
            }
        );

        release_tx.send(()).unwrap();
        let (was_cancelled, observed_deadline) =
            flag_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(!was_cancelled);
        assert_eq!(observed_deadline, t0 + Duration::from_secs(10));
        assert_eq!(
            *a_rx.recv_timeout(Duration::from_secs(5)).unwrap().unwrap(),
            100
        );
        handle_a.complete();
        wait_until_coordinator_idle(&gate, &coordinator);

        // Short-deadline leader A expiring while long-deadline follower B waits
        // keeps the flight alive until B's deadline.
        let (entered2_tx, entered2_rx) = mpsc::channel();
        let (release2_tx, release2_rx) = mpsc::channel::<()>();
        let (b2_tx, b2_rx) = mpsc::channel();
        let (skip_tx, skip_rx) = mpsc::channel();
        let handle_a2 = coordinator
            .start_or_join_with(
                "test-wc-short-leader",
                key,
                None,
                t0 + Duration::from_secs(5),
                t0,
                |_| {},
                move |control| {
                    entered2_tx.send(()).unwrap();
                    let _ = release2_rx.recv();
                    skip_tx
                        .send(control.should_skip(t0 + Duration::from_secs(6)))
                        .unwrap();
                    Ok(200)
                },
            )
            .expect("leader starts");
        entered2_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let mut handle_b2 = coordinator
            .start_or_join_with(
                "test-wc-long-follower",
                key,
                None,
                t0 + Duration::from_secs(9),
                t0 + Duration::from_secs(2),
                move |res| {
                    let _ = b2_tx.send(res);
                },
                |_| panic!("must join"),
            )
            .expect("follower joins");
        handle_a2.expire();
        assert_eq!(coordinator.total_waiter_count(), 1);
        assert_eq!(
            gate.try_acquire_for(20).unwrap_err(),
            Refusal::Busy {
                target: 20,
                stalled: None
            }
        );

        release2_tx.send(()).unwrap();
        assert!(!skip_rx.recv_timeout(Duration::from_secs(5)).unwrap());
        let val_b2 = b2_rx.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
        handle_b2.complete();
        assert_eq!(*val_b2, 200);
        assert_eq!(Arc::strong_count(&val_b2), 1);
        wait_until_coordinator_idle(&gate, &coordinator);

        // Both leader A and retry B expiring removes all waiters cleanly.
        let (entered3_tx, entered3_rx) = mpsc::channel();
        let (release3_tx, release3_rx) = mpsc::channel::<()>();
        let handle_a3 = coordinator
            .start_or_join_with(
                "test-wc-both-expire",
                key,
                None,
                t0 + Duration::from_secs(5),
                t0,
                |_| {},
                move |_| {
                    entered3_tx.send(()).unwrap();
                    let _ = release3_rx.recv();
                    Ok(300)
                },
            )
            .expect("leader starts");
        entered3_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        handle_a3.expire();
        let handle_b3 = coordinator
            .start_or_join_with(
                "test-wc-both-expire-b",
                key,
                None,
                t0 + Duration::from_secs(10),
                t0 + Duration::from_secs(5),
                |_| {},
                |_| panic!("must join"),
            )
            .expect("retry joins");
        handle_b3.expire();
        assert_eq!(coordinator.total_waiter_count(), 0);
        assert!(matches!(
            gate.try_acquire_for(20),
            Err(Refusal::Busy {
                stalled: Some(_),
                ..
            })
        ));
        release3_tx.send(()).unwrap();
        wait_until_coordinator_idle(&gate, &coordinator);
    }

    #[test]
    fn window_capture_coordinator_error_and_panic_wake_all_waiters_without_leaking() {
        let gate = open_gate();
        let coordinator = WindowCaptureCoordinator::<u32>::new(Arc::clone(&gate));
        let t0 = Instant::now();
        let deadline = t0 + Duration::from_secs(5);
        let key = WindowCaptureFlightKey {
            window_id: 30,
            max_dim: 0,
        };

        // 1. Worker error wakes both leader and follower.
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let (a_tx, a_rx) = mpsc::channel();
        let (b_tx, b_rx) = mpsc::channel();
        let mut handle_a = coordinator
            .start_or_join_with(
                "test-wc-err",
                key,
                None,
                deadline,
                t0,
                move |res| {
                    let _ = a_tx.send(res);
                },
                move |_| {
                    entered_tx.send(()).unwrap();
                    let _ = release_rx.recv();
                    anyhow::bail!("capture backend boom")
                },
            )
            .expect("leader starts");
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let mut handle_b = coordinator
            .start_or_join_with(
                "test-wc-err-b",
                key,
                None,
                deadline,
                t0,
                move |res| {
                    let _ = b_tx.send(res);
                },
                |_| panic!("must join"),
            )
            .expect("follower joins");
        release_tx.send(()).unwrap();
        let err_a = a_rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap_err();
        let err_b = b_rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap_err();
        handle_a.complete();
        handle_b.complete();
        assert_eq!(err_a.outcome, CaptureAttemptOutcome::Error);
        assert_eq!(err_b.outcome, CaptureAttemptOutcome::Error);
        assert!(err_a.message.contains("capture backend boom"));
        assert!(err_b.message.contains("capture backend boom"));
        wait_until_coordinator_idle(&gate, &coordinator);

        // 2. Worker panic wakes both leader and follower without poisoning or leaking.
        let (p_entered_tx, p_entered_rx) = mpsc::channel();
        let (p_release_tx, p_release_rx) = mpsc::channel::<()>();
        let (pa_tx, pa_rx) = mpsc::channel();
        let (pb_tx, pb_rx) = mpsc::channel();
        let mut handle_pa = coordinator
            .start_or_join_with(
                "test-wc-panic",
                key,
                None,
                deadline,
                t0,
                move |res| {
                    let _ = pa_tx.send(res);
                },
                move |_| -> anyhow::Result<u32> {
                    p_entered_tx.send(()).unwrap();
                    let _ = p_release_rx.recv();
                    panic!("worker crashed")
                },
            )
            .expect("leader starts");
        p_entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let mut handle_pb = coordinator
            .start_or_join_with(
                "test-wc-panic-b",
                key,
                None,
                deadline,
                t0,
                move |res| {
                    let _ = pb_tx.send(res);
                },
                |_| panic!("must join"),
            )
            .expect("follower joins");
        p_release_tx.send(()).unwrap();
        let perr_a = pa_rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap_err();
        let perr_b = pb_rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap_err();
        handle_pa.complete();
        handle_pb.complete();
        assert_eq!(perr_a.outcome, CaptureAttemptOutcome::Error);
        assert_eq!(perr_b.outcome, CaptureAttemptOutcome::Error);
        assert!(perr_a.message.contains("ended without a result"));
        assert!(perr_b.message.contains("ended without a result"));
        wait_until_coordinator_idle(&gate, &coordinator);

        // Coordinator remains healthy after panic.
        let (c_tx, c_rx) = mpsc::channel();
        let mut handle_c = coordinator
            .start_or_join_with(
                "test-wc-after-panic",
                key,
                None,
                deadline,
                t0,
                move |res| {
                    let _ = c_tx.send(res);
                },
                |_| Ok(42),
            )
            .expect("subsequent capture starts after panic");
        assert_eq!(
            *c_rx.recv_timeout(Duration::from_secs(5)).unwrap().unwrap(),
            42
        );
        handle_c.complete();
        wait_until_coordinator_idle(&gate, &coordinator);
    }

    #[test]
    fn capture_on_space_coalesces_stalled_retry_and_skips_skylight_for_other_window() {
        let gate = open_gate();
        let coordinator = Arc::new(WindowCaptureCoordinator::<CapturedWindow>::new(Arc::clone(
            &gate,
        )));
        let spawns = Arc::new(AtomicUsize::new(0));
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let t0 = Instant::now();

        // Caller A starts (wid=10, max_dim=0) and times out at 5s.
        let clock_a = Cell::new(t0);
        let deadline_a = t0 + Duration::from_secs(5);
        let coord_a = Arc::clone(&coordinator);
        let spawns_a = Arc::clone(&spawns);
        let (a_tx, _a_rx) = mpsc::channel::<RaceEvent>();
        let mut entered_tx = Some(entered_tx);
        let mut release_rx = Some(release_rx);
        let outcome_a = capture_on_space_with(
            10,
            false,
            deadline_a,
            || clock_a.get(),
            |until| {
                entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                clock_a.set(until);
                RaceWait::Timeout
            },
            move |wid, full_deadline| {
                let a_tx = a_tx.clone();
                let spawns_a = Arc::clone(&spawns_a);
                let entered_tx = entered_tx.take().expect("caller A starts once");
                let release_rx = release_rx.take().expect("caller A starts once");
                coord_a
                    .start_or_join_with(
                        "test-e2e-sck",
                        WindowCaptureFlightKey {
                            window_id: wid,
                            max_dim: 0,
                        },
                        None,
                        full_deadline,
                        t0,
                        move |res| {
                            let _ = a_tx.send(map_sck_race_event(res));
                        },
                        move |_| {
                            spawns_a.fetch_add(1, Ordering::AcqRel);
                            entered_tx.send(()).unwrap();
                            let _ = release_rx.recv();
                            Ok(CapturedWindow::unverified(png(b"coalesced".to_vec())))
                        },
                    )
                    .map(SckFlight::Coalesced)
            },
            |_, _| panic!("shell must not run on SCK timeout"),
            |_, _| panic!("skylight must not run on SCK timeout"),
        );
        assert!(outcome_a.timed_out);
        assert_eq!(spawns.load(Ordering::Acquire), 1);

        // Caller C asks for (wid=11, max_dim=0) while wid=10 is stalled ->
        // gets Stalled immediately with 0 screencapture and 0 SkyLight calls.
        let clock_c = Cell::new(t0 + Duration::from_millis(5_050));
        let deadline_c = t0 + Duration::from_millis(10_050);
        let coord_c = Arc::clone(&coordinator);
        let (c_tx, _c_rx) = mpsc::channel::<RaceEvent>();
        let outcome_c = capture_on_space_with(
            11,
            false,
            deadline_c,
            || clock_c.get(),
            |_| panic!("must not wait when start_sck returns Stalled"),
            move |wid, full_deadline| {
                let c_tx = c_tx.clone();
                coord_c
                    .start_or_join_with(
                        "test-e2e-other",
                        WindowCaptureFlightKey {
                            window_id: wid,
                            max_dim: 0,
                        },
                        None,
                        full_deadline,
                        t0 + Duration::from_millis(5_050),
                        move |res| {
                            let _ = c_tx.send(map_sck_race_event(res));
                        },
                        |_| panic!("must not spawn while stalled"),
                    )
                    .map(SckFlight::Coalesced)
            },
            |_, _| panic!("shell must not run when stalled"),
            |_, _| panic!("skylight must not run when stalled"),
        );
        assert!(outcome_c.timed_out);
        assert_eq!(
            outcome_c.attempts[0].outcome,
            CaptureAttemptOutcome::Stalled
        );
        assert_eq!(
            outcome_c.attempts[1].outcome,
            CaptureAttemptOutcome::SkippedBudget
        );
        assert_eq!(
            outcome_c.attempts[2].outcome,
            CaptureAttemptOutcome::SkippedBudget
        );

        // Caller B retries (wid=10, max_dim=0) while the worker is still running ->
        // coalesces onto the active flight and receives the frame once it finishes.
        let clock_b = Cell::new(t0 + Duration::from_millis(5_100));
        let deadline_b = t0 + Duration::from_millis(10_100);
        let coord_b = Arc::clone(&coordinator);
        let (b_tx, b_rx) = mpsc::channel::<RaceEvent>();
        let release_slot = Cell::new(Some(release_tx));
        let outcome_b = capture_on_space_with(
            10,
            false,
            deadline_b,
            || clock_b.get(),
            |_| {
                if let Some(release) = release_slot.take() {
                    release.send(()).unwrap();
                }
                clock_b.set(t0 + Duration::from_millis(5_200));
                RaceWait::Event(b_rx.recv_timeout(Duration::from_secs(5)).unwrap())
            },
            move |wid, full_deadline| {
                let b_tx = b_tx.clone();
                coord_b
                    .start_or_join_with(
                        "test-e2e-retry",
                        WindowCaptureFlightKey {
                            window_id: wid,
                            max_dim: 0,
                        },
                        None,
                        full_deadline,
                        t0 + Duration::from_millis(5_100),
                        move |res| {
                            let _ = b_tx.send(map_sck_race_event(res));
                        },
                        |_| panic!("retry must coalesce onto active flight"),
                    )
                    .map(SckFlight::Coalesced)
            },
            |_, _| panic!("shell must not run when coalesced SCK succeeds"),
            |_, _| panic!("skylight must not run when coalesced SCK succeeds"),
        );
        assert_eq!(outcome_b.result.unwrap(), png(b"coalesced".to_vec()));
        assert_eq!(outcome_b.backend, Some(CaptureBackend::Screencapturekit));
        assert!(!outcome_b.timed_out);
        assert_eq!(outcome_b.elapsed_ms, 100);
        assert_eq!(spawns.load(Ordering::Acquire), 1);
        wait_until_coordinator_idle(&gate, &coordinator);
    }

    #[test]
    fn capture_flight_aborted_classifies_as_timeout_and_marks_synthetic_aborts() {
        let bare = capture_flight_aborted("deadline expired");
        assert!(is_synthetic_deadline_or_cancel_abort(&bare));
        let worker_bare = NativeWorkerError::from_anyhow(bare);
        assert!(matches!(worker_bare, NativeWorkerError::TimedOut(_)));
        assert_eq!(worker_bare.outcome(), CaptureAttemptOutcome::Timeout);

        let wrapped = capture_flight_aborted("deadline expired").context("retry after rebuild");
        assert!(is_synthetic_deadline_or_cancel_abort(&wrapped));
        let worker_wrapped = NativeWorkerError::from_anyhow(wrapped);
        assert!(matches!(worker_wrapped, NativeWorkerError::TimedOut(_)));
        assert_eq!(worker_wrapped.outcome(), CaptureAttemptOutcome::Timeout);

        let sc_timeout =
            anyhow::Error::new(ShareableContentError::TimedOut("superseded".into())).context("ctx");
        assert!(is_synthetic_deadline_or_cancel_abort(&sc_timeout));
        assert_eq!(
            NativeWorkerError::from_anyhow(sc_timeout).outcome(),
            CaptureAttemptOutcome::Timeout
        );

        for non_synthetic in [
            anyhow::Error::new(ShareableContentError::Stalled("stuck".into())),
            anyhow::Error::new(ShareableContentError::Busy("busy".into())),
            anyhow::Error::new(ShareableContentError::Failed("denied".into())),
            anyhow::anyhow!("unexpected backend failure"),
        ] {
            assert!(!is_synthetic_deadline_or_cancel_abort(&non_synthetic));
        }
    }

    #[test]
    fn window_capture_control_should_skip_rechecks_state_before_aborting() {
        let gate = open_gate();
        let coordinator = WindowCaptureCoordinator::<u32>::new(Arc::clone(&gate));
        let t0 = Instant::now();
        let deadline_a = t0 + Duration::from_secs(5);
        let deadline_b = t0 + Duration::from_secs(12);
        let key = WindowCaptureFlightKey {
            window_id: 41,
            max_dim: 0,
        };

        let (entered_tx, entered_rx) = mpsc::channel();
        let (check_tx, check_rx) = mpsc::channel::<()>();
        let (result_tx, result_rx) = mpsc::channel();
        let handle_a = coordinator
            .start_or_join_with(
                "test-wc-recheck",
                key,
                None,
                deadline_a,
                t0,
                |_| {},
                move |control| {
                    entered_tx.send(()).unwrap();
                    check_rx.recv().unwrap();
                    // Simulate a stale lock-free observation on the fast path
                    // (0 waiters, cancelled, expired deadline) after Caller B
                    // already registered in coordinator state.
                    control.deadline.set(t0);
                    control.cancelled.store(true, Ordering::Release);
                    control.waiters.store(0, Ordering::Release);
                    let skip = control.should_skip(t0 + Duration::from_secs(6));
                    result_tx
                        .send((
                            skip,
                            control.waiters.load(Ordering::Acquire),
                            control.cancelled.load(Ordering::Acquire),
                            control.deadline.current(),
                        ))
                        .unwrap();
                    Ok(7)
                },
            )
            .expect("leader starts");
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        handle_a.expire();
        let (b_tx, b_rx) = mpsc::channel();
        let mut handle_b = coordinator
            .start_or_join_with(
                "test-wc-recheck-b",
                key,
                None,
                deadline_b,
                t0 + Duration::from_secs(6),
                move |res| {
                    let _ = b_tx.send(res);
                },
                |_| panic!("must join"),
            )
            .expect("retry joins");

        check_tx.send(()).unwrap();
        let (skip, waiters, cancelled, deadline) =
            result_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(
            !skip,
            "slow-path state recheck must keep active retry alive"
        );
        assert_eq!(waiters, 1);
        assert!(!cancelled);
        assert_eq!(deadline, deadline_b);
        assert_eq!(
            *b_rx.recv_timeout(Duration::from_secs(5)).unwrap().unwrap(),
            7
        );
        handle_b.complete();
        wait_until_coordinator_idle(&gate, &coordinator);
    }

    #[test]
    fn window_capture_synthetic_abort_hands_off_single_retry_without_skylight() {
        let key = WindowCaptureFlightKey {
            window_id: 42,
            max_dim: 0,
        };

        // 1. Retry joining while worker is unwinding from CaptureFlightAborted
        //    or ShareableContentError::TimedOut transparently starts a fresh
        //    flight once the gate reopens, with zero shell or SkyLight calls.
        for use_shareable_timeout in [false, true] {
            let gate = open_gate();
            let coordinator = Arc::new(WindowCaptureCoordinator::<CapturedWindow>::new(
                Arc::clone(&gate),
            ));
            let spawns = Arc::new(AtomicUsize::new(0));
            let t0 = Instant::now();
            let (entered_tx, entered_rx) = mpsc::channel();
            let (abort_tx, abort_rx) = mpsc::channel::<()>();
            let (saw_skip_tx, saw_skip_rx) = mpsc::channel();
            let (finish_tx, finish_rx) = mpsc::channel::<()>();
            let spawns_a = Arc::clone(&spawns);
            let handle_a = coordinator
                .start_or_join_with(
                    "test-wc-abort-leader",
                    key,
                    None,
                    t0 + Duration::from_secs(5),
                    t0,
                    |_| {},
                    move |control| {
                        spawns_a.fetch_add(1, Ordering::AcqRel);
                        entered_tx.send(()).unwrap();
                        abort_rx.recv().unwrap();
                        saw_skip_tx
                            .send(control.should_skip(t0 + Duration::from_secs(6)))
                            .unwrap();
                        // Pause while unwinding after deciding to abort so
                        // Caller B attaches before FinishGuard::drop runs.
                        finish_rx.recv().unwrap();
                        if use_shareable_timeout {
                            Err(anyhow::Error::new(ShareableContentError::TimedOut(
                                "SCShareableContent::get timed out: capture superseded".into(),
                            )))
                        } else {
                            Err(capture_flight_aborted("capture deadline expired"))
                        }
                    },
                )
                .expect("leader starts");
            entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            handle_a.expire();
            abort_tx.send(()).unwrap();
            assert!(saw_skip_rx.recv_timeout(Duration::from_secs(5)).unwrap());

            let clock_b = Cell::new(t0 + Duration::from_millis(10));
            let deadline_b = t0 + Duration::from_secs(10);
            let coord_b = Arc::clone(&coordinator);
            let spawns_b = Arc::clone(&spawns);
            let (b_tx, b_rx) = mpsc::channel::<RaceEvent>();
            let finish_slot = Cell::new(Some(finish_tx));
            let start_calls = Cell::new(0u32);
            let outcome = capture_on_space_with(
                key.window_id,
                false,
                deadline_b,
                || clock_b.get(),
                |_| {
                    if let Some(release) = finish_slot.take() {
                        release.send(()).unwrap();
                    }
                    clock_b.set(clock_b.get() + Duration::from_millis(5));
                    RaceWait::Event(b_rx.recv_timeout(Duration::from_secs(5)).unwrap())
                },
                |wid, full_deadline| {
                    start_calls.set(start_calls.get() + 1);
                    let tx = b_tx.clone();
                    let spawns = Arc::clone(&spawns_b);
                    coord_b
                        .start_or_join_with(
                            "test-wc-abort-retry",
                            WindowCaptureFlightKey {
                                window_id: wid,
                                max_dim: 0,
                            },
                            None,
                            full_deadline,
                            clock_b.get(),
                            move |res| {
                                let _ = tx.send(map_sck_race_event(res));
                            },
                            move |_| {
                                spawns.fetch_add(1, Ordering::AcqRel);
                                Ok(CapturedWindow::unverified(png(b"fresh-retry".to_vec())))
                            },
                        )
                        .map(SckFlight::Coalesced)
                },
                |_, _| panic!("shell must not run on synthetic abort handoff"),
                |_, _| panic!("skylight must not run on synthetic abort handoff"),
            );
            assert_eq!(outcome.result.unwrap(), png(b"fresh-retry".to_vec()));
            assert_eq!(outcome.backend, Some(CaptureBackend::Screencapturekit));
            assert!(!outcome.timed_out);
            assert_eq!(start_calls.get(), 2);
            assert_eq!(spawns.load(Ordering::Acquire), 2);
            wait_until_coordinator_idle(&gate, &coordinator);
        }

        // 2. Retries are bounded to one attempt; if the retry also receives a
        //    synthetic abort, it fails with Timeout (never Error) and skips
        //    both screencapture and SkyLight.
        let gate = open_gate();
        let coordinator = Arc::new(WindowCaptureCoordinator::<CapturedWindow>::new(Arc::clone(
            &gate,
        )));
        let t0 = Instant::now();
        let clock = Cell::new(t0);
        let deadline = t0 + Duration::from_secs(10);
        let (tx, rx) = mpsc::channel::<RaceEvent>();
        let start_calls = Cell::new(0u32);
        let coord = Arc::clone(&coordinator);
        let outcome = capture_on_space_with(
            key.window_id,
            false,
            deadline,
            || clock.get(),
            |_| {
                clock.set(clock.get() + Duration::from_millis(2));
                RaceWait::Event(rx.recv_timeout(Duration::from_secs(5)).unwrap())
            },
            |wid, full_deadline| {
                start_calls.set(start_calls.get() + 1);
                let tx = tx.clone();
                coord
                    .start_or_join_with(
                        "test-wc-double-abort",
                        WindowCaptureFlightKey {
                            window_id: wid,
                            max_dim: 0,
                        },
                        None,
                        full_deadline,
                        clock.get(),
                        move |res| {
                            let _ = tx.send(map_sck_race_event(res));
                        },
                        |_| Err(capture_flight_aborted("capture deadline expired")),
                    )
                    .map(SckFlight::Coalesced)
            },
            |_, _| panic!("shell must not run when retry aborts with Timeout"),
            |_, _| panic!("skylight must not run when retry aborts with Timeout"),
        );
        assert!(outcome.result.is_err());
        assert!(outcome.timed_out);
        assert_eq!(start_calls.get(), 2);
        assert_eq!(outcome.attempts[0].outcome, CaptureAttemptOutcome::Timeout);
        assert_eq!(
            outcome.attempts[1].outcome,
            CaptureAttemptOutcome::SkippedBudget
        );
        assert_eq!(
            outcome.attempts[2].outcome,
            CaptureAttemptOutcome::SkippedBudget
        );
        wait_until_coordinator_idle(&gate, &coordinator);

        // 3. Sequential helper (`receive_window_capture_with_retry`) retries
        //    once on synthetic abort and succeeds, and stops after one retry.
        let attempts = Arc::new(AtomicUsize::new(0));
        let recovered = receive_window_capture_with_retry(
            key.window_id,
            Instant::now() + Duration::from_secs(5),
            Instant::now(),
            |limit, notify_tx| {
                let attempts = Arc::clone(&attempts);
                coordinator.start_or_join_with(
                    "test-wc-seq-retry",
                    key,
                    None,
                    limit,
                    Instant::now(),
                    move |res| {
                        let _ = notify_tx.send(res);
                    },
                    move |_| {
                        if attempts.fetch_add(1, Ordering::AcqRel) == 0 {
                            Err(capture_flight_aborted("capture deadline expired"))
                        } else {
                            Ok(CapturedWindow::unverified(png(b"seq-ok".to_vec())))
                        }
                    },
                )
            },
        )
        .expect("sequential retry succeeds");
        assert_eq!(recovered.image, png(b"seq-ok".to_vec()));
        assert_eq!(attempts.load(Ordering::Acquire), 2);
        wait_until_coordinator_idle(&gate, &coordinator);

        let seq_double = Arc::new(AtomicUsize::new(0));
        let seq_err = receive_window_capture_with_retry(
            key.window_id,
            Instant::now() + Duration::from_secs(5),
            Instant::now(),
            |limit, notify_tx| {
                let seq_double = Arc::clone(&seq_double);
                coordinator.start_or_join_with(
                    "test-wc-seq-double-abort",
                    key,
                    None,
                    limit,
                    Instant::now(),
                    move |res| {
                        let _ = notify_tx.send(res);
                    },
                    move |_| {
                        seq_double.fetch_add(1, Ordering::AcqRel);
                        Err(capture_flight_aborted("capture deadline expired"))
                    },
                )
            },
        )
        .expect_err("sequential double abort stops after one retry");
        assert_eq!(seq_err.outcome, CaptureAttemptOutcome::Timeout);
        assert_eq!(seq_double.load(Ordering::Acquire), 2);
        wait_until_coordinator_idle(&gate, &coordinator);

        // 4. An already-expired waiter does not receive `retry_after_abort`,
        //    and a genuine error never sets `retry_after_abort`.
        if let Some(past_start) = Instant::now().checked_sub(Duration::from_secs(2)) {
            let past_deadline = past_start + Duration::from_secs(1);
            let (exp_tx, exp_rx) = mpsc::channel();
            let mut handle = coordinator
                .start_or_join_with(
                    "test-wc-expired-waiter",
                    key,
                    None,
                    past_deadline,
                    past_start,
                    move |res| {
                        let _ = exp_tx.send(res);
                    },
                    |_| Err(capture_flight_aborted("capture deadline expired")),
                )
                .expect("starts with past window");
            let err = exp_rx
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .unwrap_err();
            handle.complete();
            assert_eq!(err.outcome, CaptureAttemptOutcome::Timeout);
            assert!(!err.retry_after_abort);
            wait_until_coordinator_idle(&gate, &coordinator);
        }
        let (gen_tx, gen_rx) = mpsc::channel();
        let mut handle = coordinator
            .start_or_join_with(
                "test-wc-genuine-err",
                key,
                None,
                Instant::now() + Duration::from_secs(5),
                Instant::now(),
                move |res| {
                    let _ = gen_tx.send(res);
                },
                |_| anyhow::bail!("genuine backend error"),
            )
            .expect("starts");
        let err = gen_rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap_err();
        handle.complete();
        assert_eq!(err.outcome, CaptureAttemptOutcome::Error);
        assert!(!err.retry_after_abort);
        wait_until_coordinator_idle(&gate, &coordinator);
    }

    #[test]
    fn wait_for_shareable_content_flight_until_checks_cancelled_first_and_tracks_dynamic_deadline()
    {
        let gate = open_gate();
        let permit = gate.try_acquire_for(0).expect("gate open");
        let flight = Arc::new(ShareableContentFlight::<u32>::new(
            0,
            Instant::now(),
            permit.deadline(),
        ));

        // 1. `cancelled` is checked before `deadline()` so an already-cancelled
        //    waiter never calls `deadline()` even when a deadline would be expired.
        let cancelled = AtomicBool::new(true);
        let calls = Cell::new(0u32);
        let wait = wait_for_shareable_content_flight_until(
            &flight,
            || {
                calls.set(calls.get() + 1);
                Some(Instant::now())
            },
            &cancelled,
        );
        assert!(matches!(wait, ShareableContentWait::Cancelled));
        assert_eq!(calls.get(), 0);

        // 2. Dynamic extension: short initial deadline is extended before the
        //    second poll, allowing the flight to finish cleanly.
        let not_cancelled = Arc::new(AtomicBool::new(false));
        let (extended_tx, extended_rx) = mpsc::channel();
        let flight_ext = Arc::clone(&flight);
        let cancel_ext = Arc::clone(&not_cancelled);
        let waiter = std::thread::spawn(move || {
            let mut poll = 0u32;
            wait_for_shareable_content_flight_until(
                &flight_ext,
                || {
                    poll += 1;
                    if poll == 1 {
                        Some(Instant::now() + Duration::from_millis(5))
                    } else {
                        if poll == 2 {
                            let _ = extended_tx.send(());
                        }
                        Some(Instant::now() + Duration::from_secs(30))
                    }
                },
                &cancel_ext,
            )
        });
        extended_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        *flight.outcome.lock().unwrap() = Some(ShareableContentFlightOutcome::Ready(Arc::new(99)));
        flight.done.notify_all();
        assert!(matches!(
            waiter.join().unwrap(),
            ShareableContentWait::Done(ShareableContentFlightOutcome::Ready(v)) if *v == 99
        ));

        // 3. Dynamic shrink: long initial deadline shrinks to expired while
        //    waiting and returns TimedOut on the next poll interval.
        let flight_shrink = Arc::new(ShareableContentFlight::<u32>::new(
            0,
            Instant::now(),
            permit.deadline(),
        ));
        let deadline_origin = Instant::now();
        let shared_deadline = Arc::new(WindowCaptureDeadline::new(
            deadline_origin,
            deadline_origin + Duration::from_secs(30),
        ));
        let (polled_tx, polled_rx) = mpsc::channel();
        let flight_s = Arc::clone(&flight_shrink);
        let deadline_s = Arc::clone(&shared_deadline);
        let cancel_s = Arc::clone(&not_cancelled);
        let shrink_waiter = std::thread::spawn(move || {
            let mut notified = false;
            wait_for_shareable_content_flight_until(
                &flight_s,
                || {
                    if !notified {
                        notified = true;
                        let _ = polled_tx.send(());
                    }
                    Some(deadline_s.current())
                },
                &cancel_s,
            )
        });
        polled_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let shrink_started = Instant::now();
        shared_deadline.set(deadline_origin);
        assert!(matches!(
            shrink_waiter.join().unwrap(),
            ShareableContentWait::TimedOut
        ));
        assert!(shrink_started.elapsed() < Duration::from_secs(2));
        drop(permit);
    }

    #[test]
    fn shareable_content_cache_get_or_fetch_with_reads_deadline_dynamically_under_lock() {
        let t0 = Instant::now();
        let gate = open_gate();
        let cache =
            ShareableContentCache::<u32>::new(Arc::clone(&gate), SHAREABLE_CONTENT_CACHE_TTL);
        let deadline = Arc::new(WindowCaptureDeadline::new(t0, t0));
        let cancelled = AtomicBool::new(false);
        let deadline_for_now = Arc::clone(&deadline);
        let lookup = cache
            .get_or_fetch_with(
                "test-sc-dynamic-deadline",
                || Some(deadline.current()),
                &cancelled,
                move || {
                    // Simulate a concurrent retry extending the deadline after
                    // entering `get_or_fetch_with` and acquiring its state lock.
                    deadline_for_now.set(t0 + Duration::from_secs(5));
                    t0
                },
                wait_for_shareable_content_flight,
                || Ok(Arc::new(55)),
            )
            .expect("dynamic deadline extension must be observed under lock");
        assert_eq!(*lookup.content, 55);
        wait_until_gate_open(&gate);
    }

    #[test]
    fn preflight_window_identity_none_does_not_wildcard_match_some() {
        let desc_a = test_window_description(50);
        let mut desc_b = test_window_description(50);
        desc_b.pid += 100;
        let id_a = PreflightWindowIdentity::from_description(50, Some(&desc_a));
        let id_b = PreflightWindowIdentity::from_description(50, Some(&desc_b));
        assert!(PreflightWindowIdentity::matches(None, None));
        assert!(PreflightWindowIdentity::matches(id_a, id_a));
        assert!(!PreflightWindowIdentity::matches(id_a, id_b));
        assert!(!PreflightWindowIdentity::matches(None, id_a));
        assert!(!PreflightWindowIdentity::matches(id_a, None));

        let gate = open_gate();
        let coordinator = WindowCaptureCoordinator::<u32>::new(Arc::clone(&gate));
        let t0 = Instant::now();
        let key = WindowCaptureFlightKey {
            window_id: 50,
            max_dim: 0,
        };
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let handle_none = coordinator
            .start_or_join_with(
                "test-wc-none-leader",
                key,
                None,
                t0 + Duration::from_secs(5),
                t0,
                |_| {},
                move |_| {
                    entered_tx.send(()).unwrap();
                    let _ = release_rx.recv();
                    Ok(1)
                },
            )
            .expect("none leader starts");
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        for preflight in [id_a, id_b] {
            let err = coordinator
                .start_or_join_with(
                    "test-wc-some-vs-none",
                    key,
                    preflight,
                    t0 + Duration::from_secs(5),
                    t0,
                    |_| panic!("Some preflight must not join None flight"),
                    |_| panic!("must not spawn while gate held"),
                )
                .err()
                .expect("Some vs None must be refused");
            assert_eq!(err.outcome, CaptureAttemptOutcome::Busy);
        }
        let handle_none_2 = coordinator
            .start_or_join_with(
                "test-wc-none-follower",
                key,
                None,
                t0 + Duration::from_secs(5),
                t0,
                |_| {},
                |_| panic!("None joins None"),
            )
            .expect("None joins None");
        assert_eq!(coordinator.total_waiter_count(), 2);
        drop(handle_none);
        drop(handle_none_2);
        release_tx.send(()).unwrap();
        wait_until_coordinator_idle(&gate, &coordinator);
    }

    #[test]
    fn window_capture_invalidate_for_and_parent_cache_bump_generation() {
        let gate = open_gate();
        let coordinator = WindowCaptureCoordinator::<u32>::new(Arc::clone(&gate));
        let t0 = Instant::now();
        let key = WindowCaptureFlightKey {
            window_id: 60,
            max_dim: 0,
        };
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let handle_a = coordinator
            .start_or_join_with(
                "test-wc-inv-for",
                key,
                None,
                t0 + Duration::from_secs(5),
                t0,
                |_| {},
                move |_| {
                    entered_tx.send(()).unwrap();
                    let _ = release_rx.recv();
                    Ok(1)
                },
            )
            .expect("leader starts");
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        let gen_before = coordinator.generation();
        // Invalidating an unrelated window leaves window 60 joinable.
        coordinator.invalidate_for(61);
        assert_eq!(coordinator.generation(), gen_before);
        let handle_b = coordinator
            .start_or_join_with(
                "test-wc-inv-for-join",
                key,
                None,
                t0 + Duration::from_secs(5),
                t0,
                |_| {},
                |_| panic!("must still join"),
            )
            .expect("unrelated window invalidation keeps flight joinable");
        drop(handle_b);

        // Invalidating window 60 bumps generation and blocks joining.
        coordinator.invalidate_for(60);
        assert_eq!(coordinator.generation(), gen_before.wrapping_add(1));
        let err = coordinator
            .start_or_join_with(
                "test-wc-inv-for-blocked",
                key,
                None,
                t0 + Duration::from_secs(5),
                t0,
                |_| panic!("must not join after invalidate_for"),
                |_| panic!("must not spawn while gate held"),
            )
            .err()
            .expect("invalidated flight refused");
        assert_eq!(err.outcome, CaptureAttemptOutcome::Busy);

        drop(handle_a);
        release_tx.send(()).unwrap();
        wait_until_coordinator_idle(&gate, &coordinator);

        // Global `invalidate_window_parent_cache` advances coordinator generation.
        let global_before = window_capture_coordinator().generation();
        invalidate_window_parent_cache();
        assert_ne!(window_capture_coordinator().generation(), global_before);
    }

    #[test]
    fn evict_cached_plan_with_scopes_invalidation_and_handles_missing_entry() {
        let gate = open_gate();
        let coordinator = WindowCaptureCoordinator::<u32>::new(Arc::clone(&gate));
        let cache: Mutex<TimedCache<WindowPlanCacheKey, Arc<u32>>> =
            Mutex::new(TimedCache::new(WINDOW_PLAN_CACHE_TTL, 8));
        let t0 = Instant::now();
        let key = WindowCaptureFlightKey {
            window_id: 70,
            max_dim: 0,
        };
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let handle = coordinator
            .start_or_join_with(
                "test-wc-evict",
                key,
                None,
                t0 + Duration::from_secs(5),
                t0,
                |_| {},
                move |_| {
                    entered_tx.send(()).unwrap();
                    let _ = release_rx.recv();
                    Ok(1)
                },
            )
            .expect("leader starts");
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        let gen0 = coordinator.generation();
        let plan_keep = Arc::new(1u32);
        cache.lock().unwrap().insert_at(
            (70, WindowCaptureMode::Snapshot),
            Arc::clone(&plan_keep),
            t0,
        );
        // Self-eviction for unchanged identity removes cache entry without invalidating.
        assert!(evict_cached_plan_with(
            &cache,
            &coordinator,
            70,
            WindowCaptureMode::Snapshot,
            &plan_keep,
            PlanEvictionInvalidation::KeepCurrentFlight,
        ));
        assert_eq!(coordinator.generation(), gen0);

        // LiveStream eviction never invalidates a Snapshot flight.
        let plan_live = Arc::new(2u32);
        cache.lock().unwrap().insert_at(
            (70, WindowCaptureMode::LiveStream),
            Arc::clone(&plan_live),
            t0,
        );
        assert!(evict_cached_plan_with(
            &cache,
            &coordinator,
            70,
            WindowCaptureMode::LiveStream,
            &plan_live,
            PlanEvictionInvalidation::IfRemoved,
        ));
        assert_eq!(coordinator.generation(), gen0);

        // Evicting another window's Snapshot plan does not invalidate window 70.
        let plan_other = Arc::new(3u32);
        cache.lock().unwrap().insert_at(
            (71, WindowCaptureMode::Snapshot),
            Arc::clone(&plan_other),
            t0,
        );
        assert!(evict_cached_plan_with(
            &cache,
            &coordinator,
            71,
            WindowCaptureMode::Snapshot,
            &plan_other,
            PlanEvictionInvalidation::IfRemoved,
        ));
        assert_eq!(coordinator.generation(), gen0);

        // `IfRemoved` on a missing plan does not invalidate.
        let plan_missing = Arc::new(4u32);
        assert!(!evict_cached_plan_with(
            &cache,
            &coordinator,
            70,
            WindowCaptureMode::Snapshot,
            &plan_missing,
            PlanEvictionInvalidation::IfRemoved,
        ));
        assert_eq!(coordinator.generation(), gen0);

        // `Unconditional` invalidates even when the stale plan was already evicted.
        assert!(!evict_cached_plan_with(
            &cache,
            &coordinator,
            70,
            WindowCaptureMode::Snapshot,
            &plan_missing,
            PlanEvictionInvalidation::Unconditional,
        ));
        assert_eq!(coordinator.generation(), gen0.wrapping_add(1));

        drop(handle);
        release_tx.send(()).unwrap();
        wait_until_coordinator_idle(&gate, &coordinator);

        // `IfRemoved` on a cached Snapshot plan for the active window invalidates.
        let (e2_tx, e2_rx) = mpsc::channel();
        let (r2_tx, r2_rx) = mpsc::channel::<()>();
        let handle2 = coordinator
            .start_or_join_with(
                "test-wc-evict-2",
                key,
                None,
                t0 + Duration::from_secs(5),
                t0,
                |_| {},
                move |_| {
                    e2_tx.send(()).unwrap();
                    let _ = r2_rx.recv();
                    Ok(2)
                },
            )
            .expect("second leader starts");
        e2_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let gen1 = coordinator.generation();
        let plan_cached = Arc::new(5u32);
        cache.lock().unwrap().insert_at(
            (70, WindowCaptureMode::Snapshot),
            Arc::clone(&plan_cached),
            t0,
        );
        assert!(evict_cached_plan_with(
            &cache,
            &coordinator,
            70,
            WindowCaptureMode::Snapshot,
            &plan_cached,
            PlanEvictionInvalidation::IfRemoved,
        ));
        assert_eq!(coordinator.generation(), gen1.wrapping_add(1));
        drop(handle2);
        r2_tx.send(()).unwrap();
        wait_until_coordinator_idle(&gate, &coordinator);
    }

    #[test]
    fn window_capture_coordinator_repeated_empty_preserves_stalled_timestamp_and_cancels() {
        let gate = open_gate();
        let coordinator = WindowCaptureCoordinator::<u32>::new(Arc::clone(&gate));
        let t0 = Instant::now();
        let key = WindowCaptureFlightKey {
            window_id: 80,
            max_dim: 0,
        };
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let (cancel_tx, cancel_rx) = mpsc::channel();
        let handle_a = coordinator
            .start_or_join_with(
                "test-wc-stalled-ts",
                key,
                None,
                t0 + Duration::from_secs(5),
                t0,
                |_| {},
                move |control| {
                    entered_tx.send(()).unwrap();
                    let _ = release_rx.recv();
                    cancel_tx
                        .send(control.cancelled().load(Ordering::Acquire))
                        .unwrap();
                    Ok(1)
                },
            )
            .expect("leader starts");
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        handle_a.expire();
        let first_since = match gate.try_acquire_for(81).unwrap_err() {
            Refusal::Busy {
                stalled: Some(since),
                ..
            } => since,
            other => panic!("expected stalled refusal, got {other:?}"),
        };
        while Instant::now() <= first_since {
            std::hint::spin_loop();
        }

        let handle_b = coordinator
            .start_or_join_with(
                "test-wc-stalled-ts-b",
                key,
                None,
                t0 + Duration::from_secs(10),
                t0 + Duration::from_secs(5),
                |_| {},
                |_| panic!("retry must join"),
            )
            .expect("retry joins");
        handle_b.expire();

        let second_since = match gate.try_acquire_for(81).unwrap_err() {
            Refusal::Busy {
                stalled: Some(since),
                ..
            } => since,
            other => panic!("expected stalled refusal, got {other:?}"),
        };
        assert_eq!(second_since, first_since);

        release_tx.send(()).unwrap();
        assert!(cancel_rx.recv_timeout(Duration::from_secs(5)).unwrap());
        wait_until_coordinator_idle(&gate, &coordinator);
    }
}
