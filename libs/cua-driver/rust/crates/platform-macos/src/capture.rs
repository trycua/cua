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
//! A process-local bounded warm cache (TTL 2s, capacity 32) reuses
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

mod frame_status;
pub(crate) use frame_status::frame_status;
pub mod live;

use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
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

    fn alloc_seq(&mut self) -> u64 {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);
        seq
    }
}

struct SecureCapturePath {
    directory: std::path::PathBuf,
    file: std::path::PathBuf,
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
        Ok(Self { directory, file })
    }
}

impl Drop for SecureCapturePath {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.file);
        let _ = std::fs::remove_dir(&self.directory);
    }
}

/// Prefer `native`; on native error or empty bytes, call `fallback`.
///
/// On non-empty native success, returns those bytes without invoking
/// fallback. When both paths fail, the error message preserves both
/// contexts. Closures are not required to be `Send`/`Sync`.
fn capture_window_with_backends<N, F>(
    window_id: u32,
    native: N,
    fallback: F,
) -> anyhow::Result<CapturedImage>
where
    N: FnOnce(u32) -> anyhow::Result<CapturedImage>,
    F: FnOnce(u32) -> anyhow::Result<CapturedImage>,
{
    match native(window_id) {
        Ok(bytes) if !bytes.is_empty() => Ok(bytes),
        Ok(_) => match fallback(window_id) {
            Ok(bytes) => Ok(bytes),
            Err(fallback_err) => Err(anyhow::anyhow!(
                "window {window_id} capture failed: native produced empty bytes; \
                 shell fallback: {fallback_err:#}"
            )),
        },
        Err(native_err) => match fallback(window_id) {
            Ok(bytes) => Ok(bytes),
            Err(fallback_err) => Err(anyhow::anyhow!(
                "window {window_id} capture failed: native: {native_err:#}; \
                 shell fallback: {fallback_err:#}"
            )),
        },
    }
}

/// Shell compatibility path: `screencapture -l <id> -x -o <tmp.png>`.
fn screenshot_window_bytes_shell(window_id: u32) -> anyhow::Result<Vec<u8>> {
    let capture = SecureCapturePath::new("window.png")?;
    let tmp_path = capture.file.to_string_lossy().into_owned();

    let output = screencapture_command(screencapture_disabled())?
        .args([
            "-l",
            &window_id.to_string(),
            "-x", // no sound
            "-o", // no shadow
            &tmp_path,
        ])
        .output()?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        if stderr.is_empty() {
            anyhow::bail!(
                "screencapture failed for window {window_id} with status {}",
                output.status
            );
        }
        anyhow::bail!(
            "screencapture failed for window {window_id} with status {}: {stderr}",
            output.status
        );
    }

    let bytes = std::fs::read(&capture.file)?;

    if bytes.is_empty() {
        anyhow::bail!("screencapture produced empty output for window {window_id}");
    }
    Ok(bytes)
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
    let Some(mode) = display.display_mode() else {
        return 1.0;
    };
    let point_width = mode.width();
    let pixel_width = mode.pixel_width();
    if point_width == 0 || pixel_width == 0 {
        return 1.0;
    }
    #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
    let ratio = (pixel_width as f64 / point_width as f64) as f32;
    if ratio.is_finite() && ratio > 0.0 {
        ratio
    } else {
        1.0
    }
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

const WINDOW_PLAN_CACHE_TTL: Duration = Duration::from_secs(2);
const WINDOW_PLAN_CACHE_CAPACITY: usize = 32;
/// Keep native capture below the public observation deadline after the AX
/// walk's own 20-second bound. The shell fallback retains its prior behavior.
const WINDOW_CAPTURE_NATIVE_TIMEOUT: Duration = Duration::from_secs(3);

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

fn run_native_capture_worker<T, F>(
    gate: &'static NativeCaptureGate,
    timeout: Duration,
    work: F,
) -> anyhow::Result<T>
where
    T: Send + 'static,
    F: FnOnce() -> anyhow::Result<T> + Send + 'static,
{
    let permit = gate.try_acquire().map_err(|held| match held {
        NativeCaptureState::Stalled { since, .. } => anyhow::anyhow!(
            "a timed-out ScreenCaptureKit worker is still blocked after {} ms",
            since.elapsed().as_millis()
        ),
        _ => anyhow::anyhow!("ScreenCaptureKit capture already in flight"),
    })?;
    let ticket = permit.ticket;
    let (sender, receiver) = mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("cua-sck-window-capture".into())
        .spawn(move || {
            let result = autoreleasepool(|_| work());
            drop(permit);
            let _ = sender.send(result);
        })
        .map_err(|error| anyhow::anyhow!("failed to start ScreenCaptureKit worker: {error}"))?;

    match receiver.recv_timeout(timeout) {
        Ok(result) => result,
        Err(mpsc::RecvTimeoutError::Timeout) => {
            gate.mark_stalled(ticket);
            anyhow::bail!(
                "ScreenCaptureKit capture timed out after {} ms",
                timeout.as_millis()
            )
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            anyhow::bail!("ScreenCaptureKit worker ended without a result")
        }
    }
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

/// Encode a ScreenCaptureKit `CGImage` as PNG after checking its geometry.
fn cgimage_to_png(
    image: &screencapturekit::screenshot_manager::CGImage,
    label: &str,
) -> anyhow::Result<Vec<u8>> {
    let frame = cgimage_to_rgba(image, label)?;
    cua_driver_core::image_utils::encode_rgba_to_png(&frame.rgba, frame.width, frame.height)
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
    capture_then_validate_identity(
        plan.identity,
        || capture_window_from_plan(window_id, plan),
        || current_window_capture_identity(window_id, plan.identity.mode),
    )
}

fn capture_snapshot_from_plan_validated(
    window_id: u32,
    plan: &std::sync::Arc<WindowCapturePlan>,
) -> anyhow::Result<CaptureIdentityValidation> {
    let outcome = capture_window_from_plan_validated(window_id, plan)?;
    capture_with_transparent_fallback(plan.uses_display_crop, outcome, || {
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
) -> anyhow::Result<CapturedImage> {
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

    match capture_snapshot_from_plan_validated(window_id, &rebuilt) {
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
/// two-second filter/config plan cache.
fn screenshot_window_bytes_sck_inner(window_id: u32) -> anyhow::Result<CapturedImage> {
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
            match capture_snapshot_from_plan_validated(window_id, &plan) {
                Ok(CaptureIdentityValidation::Matched(bytes)) => return Ok(bytes),
                Ok(CaptureIdentityValidation::Changed(actual_identity)) => {
                    return retry_after_identity_change(window_id, &plan, actual_identity);
                }
                Err(first_err) => {
                    // Drop only this Arc if it is still the cached value.
                    evict_window_capture_plan(window_id, mode, &plan);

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

                    match capture_snapshot_from_plan_validated(window_id, &rebuilt) {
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
    match capture_snapshot_from_plan_validated(window_id, &plan) {
        Ok(CaptureIdentityValidation::Matched(bytes)) => Ok(bytes),
        Ok(CaptureIdentityValidation::Changed(actual_identity)) => {
            retry_after_identity_change(window_id, &plan, actual_identity)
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
fn screenshot_window_bytes_sck(window_id: u32) -> anyhow::Result<CapturedImage> {
    run_native_capture_worker(
        native_capture_gate(),
        WINDOW_CAPTURE_NATIVE_TIMEOUT,
        move || screenshot_window_bytes_sck_inner(window_id),
    )
    .map_err(|error| {
        anyhow::anyhow!(
            "ScreenCaptureKit capture failed for window {window_id}: {error:#}; \
             using shell fallback"
        )
    })
}

/// Capture a window by its `window_id` (CGWindowID).
/// Returns raw PNG bytes or an error.
///
/// Tries ScreenCaptureKit first; falls back to the `screencapture` CLI on
/// native error or empty output.
pub fn screenshot_window_bytes(window_id: u32) -> anyhow::Result<Vec<u8>> {
    screenshot_window_image(window_id)?.into_png()
}

/// Capture a window by its `window_id` (CGWindowID), keeping the raw pixels
/// when the backend has them so the caller resizes and encodes only once
/// ([`CapturedImage::encode`]). Same backends and fallbacks as
/// [`screenshot_window_bytes`].
pub fn screenshot_window_image(window_id: u32) -> anyhow::Result<CapturedImage> {
    refuse_without_direct_capture_consent()?;
    let off_space = crate::windows::window_on_current_space_by_id(window_id) == Some(false);
    capture_window_with_space_route(
        window_id,
        off_space,
        |id| {
            capture_window_with_backends(id, screenshot_window_bytes_sck, |id| {
                screenshot_window_bytes_shell(id).map(CapturedImage::Png)
            })
        },
        screenshot_window_bytes_skylight,
    )
}

/// Route a window capture by Space.
///
/// Off the current Space, the public backends return nothing useful, so the
/// SkyLight capture goes first and the public chain is the fallback. On the
/// current Space the public chain goes first and SkyLight is the last resort.
/// When everything fails the error keeps every backend's context.
fn capture_window_with_space_route<P, S>(
    window_id: u32,
    off_space: bool,
    public: P,
    skylight: S,
) -> anyhow::Result<CapturedImage>
where
    P: FnOnce(u32) -> anyhow::Result<CapturedImage>,
    S: FnOnce(u32) -> anyhow::Result<CapturedImage>,
{
    if off_space {
        let skylight_err = match skylight(window_id) {
            Ok(bytes) if !bytes.is_empty() => return Ok(bytes),
            Ok(_) => anyhow::anyhow!("SkyLight capture produced empty bytes"),
            Err(error) => error,
        };
        return public(window_id).map_err(|public_err| {
            anyhow::anyhow!(
                "window {window_id} is on another Space; SkyLight capture: {skylight_err:#}; \
                 {public_err:#}"
            )
        });
    }
    match public(window_id) {
        Ok(bytes) => Ok(bytes),
        Err(public_err) => match skylight(window_id) {
            Ok(bytes) if !bytes.is_empty() => Ok(bytes),
            Ok(_) => Err(anyhow::anyhow!(
                "{public_err:#}; SkyLight capture produced empty bytes"
            )),
            Err(skylight_err) => Err(anyhow::anyhow!(
                "{public_err:#}; SkyLight capture: {skylight_err:#}"
            )),
        },
    }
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

/// Capture a window by its `window_id` (CGWindowID).
/// Returns (base64-encoded PNG, width, height) or an error.
pub fn screenshot_window(window_id: u32) -> anyhow::Result<(String, u32, u32)> {
    let bytes = screenshot_window_bytes(window_id)?;
    let (w, h) = png_dimensions(&bytes)?;
    let b64 = BASE64.encode(&bytes);
    Ok((b64, w, h))
}

/// Capture the full main display.
/// Returns raw PNG bytes or an error.
pub fn screenshot_display_bytes() -> anyhow::Result<Vec<u8>> {
    refuse_without_direct_capture_consent()?;
    display_capture_with(
        screencapture_disabled(),
        screenshot_display_bytes_tool,
        || {
            run_native_capture_worker(
                display_capture_gate(),
                DISPLAY_CAPTURE_NATIVE_TIMEOUT,
                || screenshot_main_display_sck(None),
            )
        },
    )
}

/// Picks how to capture the whole display: `screencapture`, or ScreenCaptureKit
/// when the host turned the tool off.
fn display_capture_with<T, N>(disabled: bool, tool: T, native: N) -> anyhow::Result<Vec<u8>>
where
    T: FnOnce() -> anyhow::Result<Vec<u8>>,
    N: FnOnce() -> anyhow::Result<Vec<u8>>,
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

fn display_capture_gate() -> &'static NativeCaptureGate {
    static GATE: NativeCaptureGate = NativeCaptureGate::new();
    &GATE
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

/// Capture the main display for the agent with the Driver's cursor overlay
/// window left out, and report how that went.
///
/// `screencapture` cannot leave a window out and costs a process and a file,
/// so it is only the fallback when ScreenCaptureKit fails.
pub fn screenshot_display_bytes_excluding_overlay() -> anyhow::Result<(
    Vec<u8>,
    cursor_overlay::capture_exclusion::AgentOverlayCapture,
)> {
    use cursor_overlay::capture_exclusion::{capture_excluding_overlays, ResidualCheck};
    refuse_without_direct_capture_consent()?;
    crate::display_awake::wake_for_capture()?;
    capture_excluding_overlays(&OverlayExcluder, |overlay| {
        let Some(&overlay_window_id) = overlay else {
            return match run_native_capture_worker(
                display_capture_gate(),
                DISPLAY_CAPTURE_NATIVE_TIMEOUT,
                || screenshot_main_display_sck(None),
            ) {
                Ok(bytes) => Ok((bytes, ResidualCheck::Clean)),
                // With `screencapture` off the fallback is this same capture.
                Err(error) if screencapture_disabled() => Err(error),
                Err(error) => {
                    tracing::warn!("ScreenCaptureKit display capture failed: {error:#}");
                    Ok((screenshot_display_bytes()?, ResidualCheck::Clean))
                }
            };
        };
        match run_native_capture_worker(
            display_capture_gate(),
            DISPLAY_CAPTURE_NATIVE_TIMEOUT,
            move || screenshot_main_display_sck(Some(overlay_window_id)),
        ) {
            Ok(bytes) => Ok((bytes, ResidualCheck::Clean)),
            Err(error) => {
                tracing::warn!(
                    "ScreenCaptureKit display capture without the overlay failed: {error:#}"
                );
                let bytes = screenshot_display_bytes()?;
                Ok((
                    bytes,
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

/// Main display at native pixel size through a ScreenCaptureKit display
/// filter, with `excluded_window_id` (the overlay) left out. Requires macOS 14
/// for `SCScreenshotManager`.
///
/// `SCScreenshotManager.captureImage(in:)` would skip the shareable-content
/// query, but macOS keeps the `CGImage` and `IOSurface` of every call alive
/// for the life of the process.
fn screenshot_main_display_sck(excluded_window_id: Option<u32>) -> anyhow::Result<Vec<u8>> {
    use core_graphics::display::CGMainDisplayID;
    use screencapturekit::prelude::{SCContentFilter, SCShareableContent, SCStreamConfiguration};
    use screencapturekit::screenshot_manager::SCScreenshotManager;

    let content = SCShareableContent::get()
        .map_err(|e| anyhow::anyhow!("SCShareableContent::get failed: {e}"))?;
    // SAFETY: CGMainDisplayID takes no arguments and only reads WindowServer state.
    let main_display_id = unsafe { CGMainDisplayID() };
    let display = content
        .displays()
        .into_iter()
        .find(|display| display.display_id() == main_display_id)
        .ok_or_else(|| {
            anyhow::anyhow!("ScreenCaptureKit does not list the main display {main_display_id}")
        })?;
    let overlay = excluded_window_id
        .map(|window_id| {
            content
                .windows()
                .into_iter()
                .find(|window| window.window_id() == window_id)
                .ok_or_else(|| {
                    anyhow::anyhow!("ScreenCaptureKit does not list the overlay window {window_id}")
                })
        })
        .transpose()?;

    let mut filter = SCContentFilter::create()
        .with_display(&display)
        .with_excluding_windows(&overlay.iter().collect::<Vec<_>>())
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
    cgimage_to_png(&image, "main display")
}

/// Skip an implicit capture that would make macOS show its one-time
/// direct-capture consent over the user's window (CUA-1792).
fn refuse_without_direct_capture_consent() -> anyhow::Result<()> {
    match crate::capture_consent::capture_blocked_reason() {
        Some(reason) => Err(anyhow::anyhow!(reason)),
        None => Ok(()),
    }
}

/// Take one tiny frame of the main display through ScreenCaptureKit.
///
/// Listing shareable content does not make macOS ask for its direct-capture
/// consent; the first real capture does. The explicit grant flow calls this so
/// the consent appears there, while the user expects system prompts, and not
/// later over their window. Returns whether the frame came back.
pub fn capture_probe_frame() -> bool {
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

/// Capture the main display and return (base64-encoded PNG, width, height).
pub fn screenshot_display() -> anyhow::Result<(String, u32, u32)> {
    let bytes = screenshot_display_bytes()?;
    let (w, h) = png_dimensions(&bytes)?;
    let b64 = BASE64.encode(&bytes);
    Ok((b64, w, h))
}

// PNG/JPEG/resize/crosshair helpers — re-exports of the shared
// `cua_driver_core::image_utils` module. The previous file-local copies were
// near-identical to the Windows and Linux versions; the dedup-audit
// (2026-05) moved them all to one place. See
// `CUA_DRIVER_RS_DEDUP_AUDIT.md` for the audit trail.

/// Convert raw PNG bytes to JPEG at the given quality (1-95).
pub fn png_bytes_to_jpeg(png_bytes: &[u8], quality: u8) -> anyhow::Result<Vec<u8>> {
    cua_driver_core::image_utils::png_bytes_to_jpeg(png_bytes, quality)
}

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

    #[test]
    fn off_space_window_uses_skylight_before_public_backends() {
        let public_calls = Cell::new(0u32);
        let got = capture_window_with_space_route(
            7,
            true,
            |_| {
                public_calls.set(public_calls.get() + 1);
                anyhow::bail!("public backends must not run when SkyLight succeeds off-Space")
            },
            |window_id| Ok(png(format!("sky-{window_id}").into_bytes())),
        )
        .expect("off-Space SkyLight capture should succeed");
        assert_eq!(got, png(b"sky-7".to_vec()));
        assert_eq!(public_calls.get(), 0);
    }

    #[test]
    fn off_space_skylight_failure_falls_back_to_public_backends() {
        let got = capture_window_with_space_route(
            7,
            true,
            |_| Ok(png(b"public".to_vec())),
            |_| anyhow::bail!("SPI missing"),
        )
        .expect("public fallback should run");
        assert_eq!(got, png(b"public".to_vec()));

        let got = capture_window_with_space_route(
            7,
            true,
            |_| Ok(png(b"public".to_vec())),
            |_| Ok(png(Vec::new())),
        )
        .expect("empty SkyLight bytes fall back");
        assert_eq!(got, png(b"public".to_vec()));
    }

    #[test]
    fn on_space_window_uses_public_backends_and_skylight_last() {
        let sky_calls = Cell::new(0u32);
        let got = capture_window_with_space_route(
            7,
            false,
            |_| Ok(png(b"public".to_vec())),
            |_| {
                sky_calls.set(sky_calls.get() + 1);
                Ok(png(b"sky".to_vec()))
            },
        )
        .expect("public capture should succeed");
        assert_eq!(got, png(b"public".to_vec()));
        assert_eq!(
            sky_calls.get(),
            0,
            "SkyLight must not run when public capture works"
        );

        let got = capture_window_with_space_route(
            7,
            false,
            |_| anyhow::bail!("sck and shell failed"),
            |_| Ok(png(b"sky".to_vec())),
        )
        .expect("SkyLight is the last resort");
        assert_eq!(got, png(b"sky".to_vec()));
    }

    #[test]
    fn space_route_errors_keep_every_backend_context() {
        let off = capture_window_with_space_route(
            7,
            true,
            |_| anyhow::bail!("public denied"),
            |_| anyhow::bail!("sky denied"),
        )
        .expect_err("all backends fail")
        .to_string();
        assert!(
            off.contains("another Space")
                && off.contains("sky denied")
                && off.contains("public denied"),
            "{off}"
        );

        let on = capture_window_with_space_route(
            7,
            false,
            |_| anyhow::bail!("public denied"),
            |_| anyhow::bail!("sky denied"),
        )
        .expect_err("all backends fail")
        .to_string();
        assert!(
            on.contains("public denied") && on.contains("sky denied"),
            "{on}"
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
        let png = cua_driver_core::image_utils::encode_rgba_to_png(&[0, 0, 0, 255], 1, 1)
            .expect("encode 1x1 PNG");

        let native_calls = Rc::new(Cell::new(0u32));
        let fallback_calls = Rc::new(Cell::new(0u32));
        let native_window_id = Rc::new(Cell::new(None::<u32>));

        let native_calls_n = Rc::clone(&native_calls);
        let native_window_id_n = Rc::clone(&native_window_id);
        let png_n = png.clone();
        let fallback_calls_f = Rc::clone(&fallback_calls);

        let got = capture_window_with_backends(
            42,
            move |window_id| {
                native_calls_n.set(native_calls_n.get() + 1);
                native_window_id_n.set(Some(window_id));
                Ok(CapturedImage::Png(png_n))
            },
            move |_window_id| {
                fallback_calls_f.set(fallback_calls_f.get() + 1);
                anyhow::bail!("shell fallback must not run when native succeeds");
            },
        )
        .expect("native capture should succeed");

        assert_eq!(native_calls.get(), 1, "native backend called once");
        assert_eq!(
            native_window_id.get(),
            Some(42),
            "native backend receives window id 42"
        );
        assert_eq!(fallback_calls.get(), 0, "shell fallback must not run");
        assert_eq!(
            got,
            CapturedImage::Png(png),
            "helper returns native PNG bytes verbatim"
        );
    }

    #[test]
    fn empty_native_capture_uses_shell_fallback() {
        let got = capture_window_with_backends(
            42,
            |_| Ok(png(Vec::new())),
            |window_id| Ok(png(format!("fallback-{window_id}").into_bytes())),
        )
        .expect("empty native capture should fall back");

        assert_eq!(got, png(b"fallback-42".to_vec()));
    }

    #[test]
    fn capture_error_preserves_native_and_fallback_contexts() {
        let error = capture_window_with_backends(
            42,
            |_| anyhow::bail!("native denied"),
            |_| anyhow::bail!("fallback denied"),
        )
        .expect_err("both capture backends should fail")
        .to_string();

        assert!(error.contains("native denied"), "{error}");
        assert!(error.contains("fallback denied"), "{error}");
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
}
