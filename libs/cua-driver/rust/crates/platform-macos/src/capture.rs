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

/// Owned ScreenCaptureKit filter + stream config for one window id.
struct WindowCapturePlan {
    filter: screencapturekit::prelude::SCContentFilter,
    config: screencapturekit::prelude::SCStreamConfiguration,
    identity: WindowCaptureIdentity,
    /// The window's own pixels inside the captured image, when the capture
    /// covers its parent and child windows too (see [`group_capture`]).
    crop: Option<PixelRect>,
}

/// A pixel rectangle inside a captured image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PixelRect {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

/// A rectangle in screen points: origin x, origin y, width, height.
type PointRect = (f64, f64, f64, f64);

/// Output size and crop for a window that has AppKit parent or child windows.
///
/// ScreenCaptureKit's single-window filter renders the whole window group
/// (the window, its parent and their child windows) and fits that group's
/// bounding box, top-left anchored, into the configured output size. Sized
/// for one window of the group, the image then shows the group scaled down
/// (a GTK dialog transient for its main window came back as the main window
/// at 40%), and pixel coordinates read off it miss. Capturing at the group's
/// size and cutting the window's own rectangle out keeps it 1:1.
///
/// `None` when the group's box is the window's own frame (no relatives on
/// screen, or children inside it), so the usual single-window size applies.
fn group_capture(
    target: PointRect,
    group: &[PointRect],
    scale: f64,
) -> anyhow::Result<Option<((u32, u32), PixelRect)>> {
    let (tx, ty, tw, th) = target;
    let (mut left, mut top, mut right, mut bottom) = (tx, ty, tx + tw, ty + th);
    for &(x, y, w, h) in group {
        if !(x.is_finite() && y.is_finite() && w > 0.0 && h > 0.0) {
            continue;
        }
        left = left.min(x);
        top = top.min(y);
        right = right.max(x + w);
        bottom = bottom.max(y + h);
    }
    let same = |a: f64, b: f64| (a - b).abs() < 0.5;
    if same(left, tx) && same(top, ty) && same(right, tx + tw) && same(bottom, ty + th) {
        return Ok(None);
    }
    let out_w = rounded_pixel_dim((right - left) * scale, "group width")?;
    let out_h = rounded_pixel_dim((bottom - top) * scale, "group height")?;
    let x = ((tx - left) * scale).round().max(0.0);
    let y = ((ty - top) * scale).round().max(0.0);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let (x, y) = (x as u32, y as u32);
    let width = rounded_pixel_dim(tw * scale, "width")?.min(out_w.saturating_sub(x));
    let height = rounded_pixel_dim(th * scale, "height")?.min(out_h.saturating_sub(y));
    if width == 0 || height == 0 {
        anyhow::bail!("window lies outside its group's capture box");
    }
    Ok(Some((
        (out_w, out_h),
        PixelRect {
            x,
            y,
            width,
            height,
        },
    )))
}

/// Cut `rect` out of a premultiplied RGBA frame.
fn crop_rgba(frame: RgbaFrame, rect: PixelRect) -> anyhow::Result<RgbaFrame> {
    let right = rect.x.checked_add(rect.width);
    let bottom = rect.y.checked_add(rect.height);
    if right.is_none_or(|r| r > frame.width) || bottom.is_none_or(|b| b > frame.height) {
        anyhow::bail!(
            "crop {rect:?} does not fit the {}x{} group capture",
            frame.width,
            frame.height
        );
    }
    let row = frame.width as usize * 4;
    let mut rgba = Vec::with_capacity(rect.width as usize * rect.height as usize * 4);
    for y in rect.y..rect.y + rect.height {
        let start = y as usize * row + rect.x as usize * 4;
        rgba.extend_from_slice(&frame.rgba[start..start + rect.width as usize * 4]);
    }
    Ok(RgbaFrame {
        width: rect.width,
        height: rect.height,
        rgba,
    })
}

/// Cheap WindowServer fingerprint used to reject a cached filter after a
/// resize/move, owner change, layer change, or CGWindowID reuse. Float fields
/// are kept as their exact bit patterns because both CGWindowList and
/// ScreenCaptureKit report the same WindowServer frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WindowCaptureIdentity {
    pid: i32,
    layer: i32,
    x: u64,
    y: u64,
    width: u64,
    height: u64,
}

impl WindowCaptureIdentity {
    fn new(pid: i32, layer: i32, x: f64, y: f64, width: f64, height: f64) -> Self {
        Self {
            pid,
            layer,
            x: x.to_bits(),
            y: y.to_bits(),
            width: width.to_bits(),
            height: height.to_bits(),
        }
    }
}

fn current_window_capture_identity(window_id: u32) -> anyhow::Result<WindowCaptureIdentity> {
    let info = crate::windows::describe_window(window_id)
        .ok_or_else(|| anyhow::anyhow!("WindowServer no longer lists window id {window_id}"))?;
    Ok(WindowCaptureIdentity::new(
        info.pid,
        info.layer,
        info.bounds.x,
        info.bounds.y,
        info.bounds.width,
        info.bounds.height,
    ))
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

fn window_plan_cache() -> &'static Mutex<TimedCache<u32, std::sync::Arc<WindowCapturePlan>>> {
    static CACHE: OnceLock<Mutex<TimedCache<u32, std::sync::Arc<WindowCapturePlan>>>> =
        OnceLock::new();
    CACHE.get_or_init(|| {
        Mutex::new(TimedCache::new(
            WINDOW_PLAN_CACHE_TTL,
            WINDOW_PLAN_CACHE_CAPACITY,
        ))
    })
}

fn lock_window_plan_cache(
) -> std::sync::MutexGuard<'static, TimedCache<u32, std::sync::Arc<WindowCapturePlan>>> {
    window_plan_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Look up shareable content, build desktop-independent filter + pixel config.
/// Runs outside the cache lock.
fn build_window_capture_plan(
    window_id: u32,
    expected_identity: WindowCaptureIdentity,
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
    let owner_pid = window
        .owning_application()
        .map(|application| application.process_id())
        .ok_or_else(|| {
            anyhow::anyhow!("ScreenCaptureKit: window id {window_id} has no owning application")
        })?;
    let actual_identity = WindowCaptureIdentity::new(
        owner_pid,
        window.window_layer(),
        frame.origin.x,
        frame.origin.y,
        frame.size.width,
        frame.size.height,
    );
    if actual_identity != expected_identity {
        anyhow::bail!(
            "ScreenCaptureKit: window id {window_id} changed identity while capture was prepared"
        );
    }

    // Desktop-independent window filter (captures only the specified window):
    // https://developer.apple.com/documentation/screencapturekit/sccontentfilter/init(desktopindependentwindow:)
    let filter = SCContentFilter::create().with_window(&window).build();

    // Pixel output size = content_rect * point_pixel_scale (macOS 14+ filter info).
    // https://docs.rs/screencapturekit/6.0.1/screencapturekit/
    let scale = f64::from(filter.point_pixel_scale());
    let (width_pts, height_pts) = {
        let rect = filter.content_rect();
        if content_rect_usable(rect) {
            (rect.size.width, rect.size.height)
        } else {
            (frame.size.width, frame.size.height)
        }
    };

    let mut out_w = rounded_pixel_dim(width_pts * scale, "width")?;
    let mut out_h = rounded_pixel_dim(height_pts * scale, "height")?;

    // A window with AppKit parent or child windows is captured with them;
    // size the image for the whole group and keep only this window's part.
    let relatives = crate::input::skylight::associated_windows(window_id);
    let group: Vec<PointRect> = if relatives.len() > 1 {
        content
            .windows()
            .into_iter()
            .filter(|w| w.window_id() != window_id && relatives.contains(&w.window_id()))
            .filter(|w| w.is_on_screen())
            .map(|w| {
                let f = w.frame();
                (f.origin.x, f.origin.y, f.size.width, f.size.height)
            })
            .collect()
    } else {
        Vec::new()
    };
    let target = (frame.origin.x, frame.origin.y, width_pts, height_pts);
    let crop = match group_capture(target, &group, scale)? {
        Some(((group_w, group_h), crop)) => {
            out_w = group_w;
            out_h = group_h;
            Some(crop)
        }
        None => None,
    };

    let config = window_capture_config(out_w, out_h);

    Ok(std::sync::Arc::new(WindowCapturePlan {
        filter,
        config,
        identity: expected_identity,
        crop,
    }))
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

    let frame = cgimage_to_rgba(&image, &format!("window {window_id}"))?;
    match plan.crop {
        Some(rect) => crop_rgba(frame, rect).map(CapturedImage::Rgba),
        None => Ok(CapturedImage::Rgba(frame)),
    }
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

fn capture_window_from_plan_validated(
    window_id: u32,
    plan: &WindowCapturePlan,
) -> anyhow::Result<CaptureIdentityValidation> {
    capture_then_validate_identity(
        plan.identity,
        || capture_window_from_plan(window_id, plan),
        || current_window_capture_identity(window_id),
    )
}

/// Drop any cached plan for `window_id`.
fn evict_window_capture_plan_for(window_id: u32) {
    let mut cache = lock_window_plan_cache();
    cache.remove_if(&window_id, |_| true);
}

fn evict_window_capture_plan(window_id: u32, plan: &std::sync::Arc<WindowCapturePlan>) {
    let mut cache = lock_window_plan_cache();
    cache.remove_if(&window_id, |stored| std::sync::Arc::ptr_eq(stored, plan));
}

/// A successful capture discovered that the window mutated. Rebuild once for
/// the observed identity; a second mutation fails closed so stale bytes can
/// never escape and the shell compatibility path can take over.
fn retry_after_identity_change(
    window_id: u32,
    stale_plan: &std::sync::Arc<WindowCapturePlan>,
    actual_identity: WindowCaptureIdentity,
) -> anyhow::Result<CapturedImage> {
    evict_window_capture_plan(window_id, stale_plan);
    let rebuilt = build_window_capture_plan(window_id, actual_identity)?;
    {
        let mut cache = lock_window_plan_cache();
        cache.insert_at(window_id, std::sync::Arc::clone(&rebuilt), Instant::now());
    }

    match capture_window_from_plan_validated(window_id, &rebuilt) {
        Ok(CaptureIdentityValidation::Matched(bytes)) => Ok(bytes),
        Ok(CaptureIdentityValidation::Changed(_)) => {
            evict_window_capture_plan(window_id, &rebuilt);
            anyhow::bail!(
                "ScreenCaptureKit: window id {window_id} changed identity again during retry"
            )
        }
        Err(error) => {
            evict_window_capture_plan(window_id, &rebuilt);
            Err(error)
        }
    }
}

/// Native ScreenCaptureKit single-frame window capture (in-process PNG).
///
/// Uses a desktop-independent window filter and `SCScreenshotManager` —
/// see module docs for Apple + crate source URLs. No subprocess/temp/base64.
/// Warm hits reuse a bounded two-second filter/config plan cache.
fn screenshot_window_bytes_sck_inner(window_id: u32) -> anyhow::Result<CapturedImage> {
    let identity = current_window_capture_identity(window_id)?;
    // A window with AppKit parent or child windows is captured as part of
    // its group, sized from every member's frame; the plan cache only tracks
    // this window's own frame, so such a plan is built fresh each time.
    if crate::input::skylight::associated_windows(window_id).len() > 1 {
        evict_window_capture_plan_for(window_id);
        let plan = build_window_capture_plan(window_id, identity)?;
        return match capture_window_from_plan_validated(window_id, &plan)? {
            CaptureIdentityValidation::Matched(bytes) => Ok(bytes),
            CaptureIdentityValidation::Changed(_) => anyhow::bail!(
                "ScreenCaptureKit: window id {window_id} changed identity while it was captured"
            ),
        };
    }
    let cached = {
        let mut cache = lock_window_plan_cache();
        cache.get_cloned_at(&window_id, Instant::now())
    };

    if let Some(plan) = cached {
        if plan.identity != identity {
            let mut cache = lock_window_plan_cache();
            cache.remove_if(&window_id, |stored| std::sync::Arc::ptr_eq(stored, &plan));
        } else {
            match capture_window_from_plan_validated(window_id, &plan) {
                Ok(CaptureIdentityValidation::Matched(bytes)) => return Ok(bytes),
                Ok(CaptureIdentityValidation::Changed(actual_identity)) => {
                    return retry_after_identity_change(window_id, &plan, actual_identity);
                }
                Err(first_err) => {
                    // Drop only this Arc if it is still the cached value.
                    evict_window_capture_plan(window_id, &plan);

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
                        cache.insert_at(window_id, std::sync::Arc::clone(&rebuilt), Instant::now());
                    }

                    match capture_window_from_plan_validated(window_id, &rebuilt) {
                        Ok(CaptureIdentityValidation::Matched(bytes)) => return Ok(bytes),
                        Ok(CaptureIdentityValidation::Changed(_)) => {
                            evict_window_capture_plan(window_id, &rebuilt);
                            return Err(anyhow::anyhow!(
                                "ScreenCaptureKit window {window_id}: cached plan capture failed: \
                             {first_err:#}; window changed identity during retry"
                            ));
                        }
                        Err(retry_err) => {
                            evict_window_capture_plan(window_id, &rebuilt);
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
        cache.insert_at(window_id, std::sync::Arc::clone(&plan), Instant::now());
    }
    match capture_window_from_plan_validated(window_id, &plan) {
        Ok(CaptureIdentityValidation::Matched(bytes)) => Ok(bytes),
        Ok(CaptureIdentityValidation::Changed(actual_identity)) => {
            retry_after_identity_change(window_id, &plan, actual_identity)
        }
        Err(error) => {
            evict_window_capture_plan(window_id, &plan);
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

/// Draw a red crosshair at pixel (cx, cy) on a PNG image and return the
/// modified PNG bytes. Used by recording's click-marker callback to
/// produce click.png.
pub fn crosshair_png_bytes(png_bytes: &[u8], cx: f64, cy: f64) -> anyhow::Result<Vec<u8>> {
    cua_driver_core::image_utils::crosshair_png_bytes(png_bytes, cx, cy)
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

    /// The SDK's private worker is host-owned but runs without `--embedded`;
    /// once marked, it gets the embedded default too.
    #[test]
    fn a_host_owned_runtime_gets_the_embedded_default() {
        treat_as_host_owned();
        assert!(host_owned_runtime());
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

    /// Regression for trycua/cua#5476: with the pointer outside the window,
    /// a pointer-showing window capture came back scaled and offset while
    /// still sized like the window, so clicks aimed from it missed by ~37 px.
    #[test]
    fn a_window_without_relatives_outside_it_keeps_its_own_size() {
        let main = (0.0, 30.0, 800.0, 632.0);
        assert_eq!(group_capture(main, &[], 2.0).unwrap(), None);
        // A dialog inside its parent leaves the parent's box unchanged.
        let dialog = (312.0, 185.0, 400.0, 332.0);
        assert_eq!(group_capture(main, &[dialog], 1.0).unwrap(), None);
    }

    #[test]
    fn a_dialog_is_cut_out_of_its_group_at_full_size() {
        // GnuCash in a 1024x768 VM: the Tip of the Day dialog (transient for
        // the main window) once moved half outside it. Captured alone, the
        // dialog came back as the 1000x722 group squeezed into 400x332.
        let main = (0.0, 30.0, 800.0, 632.0);
        let dialog = (600.0, 420.0, 400.0, 332.0);
        let (size, crop) = group_capture(dialog, &[main], 1.0).unwrap().unwrap();
        assert_eq!(size, (1000, 722));
        assert_eq!(
            crop,
            PixelRect {
                x: 600,
                y: 390,
                width: 400,
                height: 332
            }
        );
        // The parent is captured at the group's size too, and keeps its own part.
        let (size, crop) = group_capture(main, &[dialog], 2.0).unwrap().unwrap();
        assert_eq!(size, (2000, 1444));
        assert_eq!(
            crop,
            PixelRect {
                x: 0,
                y: 0,
                width: 1600,
                height: 1264
            }
        );
    }

    #[test]
    fn a_group_crop_keeps_exactly_the_window_rows() {
        // 4x3 frame whose pixel value is its index.
        let frame = RgbaFrame {
            width: 4,
            height: 3,
            rgba: (0u8..12).flat_map(|i| [i, i, i, 255]).collect(),
        };
        let cut = crop_rgba(
            frame,
            PixelRect {
                x: 1,
                y: 1,
                width: 2,
                height: 2,
            },
        )
        .unwrap();
        assert_eq!((cut.width, cut.height), (2, 2));
        let firsts: Vec<u8> = cut.rgba.chunks(4).map(|px| px[0]).collect();
        assert_eq!(firsts, vec![5, 6, 9, 10]);
        let small = RgbaFrame {
            width: 2,
            height: 2,
            rgba: vec![0; 16],
        };
        assert!(crop_rgba(
            small,
            PixelRect {
                x: 1,
                y: 0,
                width: 2,
                height: 1
            }
        )
        .is_err());
    }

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
        assert!(!png.is_empty(), "PNG bytes must be non-empty");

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
    fn window_capture_identity_changes_with_owner_layer_or_frame() {
        let original = WindowCaptureIdentity::new(10, 0, 1.0, 2.0, 800.0, 600.0);
        assert_ne!(
            original,
            WindowCaptureIdentity::new(11, 0, 1.0, 2.0, 800.0, 600.0)
        );
        assert_ne!(
            original,
            WindowCaptureIdentity::new(10, 1, 1.0, 2.0, 800.0, 600.0)
        );
        assert_ne!(
            original,
            WindowCaptureIdentity::new(10, 0, 1.0, 2.0, 801.0, 600.0)
        );
    }

    #[test]
    fn post_capture_identity_change_never_returns_stale_bytes() {
        let before = WindowCaptureIdentity::new(10, 0, 1.0, 2.0, 800.0, 600.0);
        let after = WindowCaptureIdentity::new(10, 0, 5.0, 2.0, 800.0, 600.0);

        let outcome =
            capture_then_validate_identity(before, || Ok(png(vec![1, 2, 3])), || Ok(after))
                .expect("capture and identity read succeed");

        assert!(matches!(
            outcome,
            CaptureIdentityValidation::Changed(identity) if identity == after
        ));
    }

    #[test]
    fn second_identity_change_during_retry_also_fails_closed() {
        let first = WindowCaptureIdentity::new(10, 0, 1.0, 2.0, 800.0, 600.0);
        let second = WindowCaptureIdentity::new(10, 0, 5.0, 2.0, 800.0, 600.0);
        let third = WindowCaptureIdentity::new(10, 0, 5.0, 2.0, 900.0, 600.0);

        let first_attempt =
            capture_then_validate_identity(first, || Ok(png(vec![1])), || Ok(second))
                .expect("first attempt completes");
        assert!(matches!(
            first_attempt,
            CaptureIdentityValidation::Changed(identity) if identity == second
        ));

        let retry = capture_then_validate_identity(second, || Ok(png(vec![2])), || Ok(third))
            .expect("retry completes");
        assert!(matches!(
            retry,
            CaptureIdentityValidation::Changed(identity) if identity == third
        ));
    }

    #[test]
    fn identity_mismatch_eviction_does_not_clobber_replacement_cache_entry() {
        let now = Instant::now();
        let mut cache = TimedCache::new(Duration::from_secs(2), 1);
        let stale = std::sync::Arc::new(1u8);
        let replacement = std::sync::Arc::new(2u8);
        cache.insert_at(42, std::sync::Arc::clone(&stale), now);

        // Model another capture refreshing the same key before this stale
        // attempt handles its post-capture identity mismatch.
        cache.insert_at(42, std::sync::Arc::clone(&replacement), now);
        assert!(!cache.remove_if(&42, |stored| { std::sync::Arc::ptr_eq(stored, &stale) }));

        let stored = cache
            .get_cloned_at(&42, now)
            .expect("replacement remains cached");
        assert!(std::sync::Arc::ptr_eq(&stored, &replacement));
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
