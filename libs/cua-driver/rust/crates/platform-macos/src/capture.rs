// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Window and display screenshots.
//!
//! ScreenCaptureKit takes every picture it can. The other two backends exist
//! because macOS leaves gaps:
//!
//! - ScreenCaptureKit and `screencapture` return nothing for a window on a
//!   Space the user is not looking at. The private SkyLight call
//!   `SLSHWCaptureWindowList` reads the window's backing store without
//!   switching Spaces, ordering windows or activating anything, so it goes
//!   first there (CUA-1351).
//! - `/usr/sbin/screencapture` answers for a window ScreenCaptureKit refuses.
//!   It is a separate Apple tool whose privacy access macOS judges against the
//!   host app, so it can raise prompts the in-process path never does, and it
//!   writes the picture to a temporary file (#5938). An embedded driver keeps
//!   it off (see [`DISABLE_SCREENCAPTURE_ENV`]).
//!
//! Nothing is remembered between captures. A window is looked up, captured and
//! looked up again, and a picture is only handed out when the window is still
//! the one that was asked for. The only statics are the gates that keep a
//! blocked system call from piling up threads, and the warm-up report.

mod frame_status;
pub(crate) use frame_status::frame_status;
pub mod live;

use crate::windows::{describe_window, overlap_area, WindowBounds, WindowDescription};
use cua_driver_core::capture_warmup::CaptureWarmup;
use cua_driver_core::image_utils::capped_dimensions;
pub use cua_driver_core::image_utils::{CapturedImage, RgbaFrame};
use cua_driver_core::single_flight::{Refusal, SingleFlight, Unanswered};
use screencapturekit::cg::CGRect;
use screencapturekit::prelude::{SCContentFilter, SCShareableContent, SCStreamConfiguration};
use screencapturekit::screenshot_manager::SCScreenshotManager;
use screencapturekit::shareable_content::SCWindow;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, OnceLock};
use std::time::{Duration, Instant};

/// How long a window capture may take over all backends unless the caller says
/// otherwise.
pub const DEFAULT_WINDOW_CAPTURE_TIMEOUT: Duration =
    Duration::from_millis(cua_driver_core::tool_schema::CAPTURE_TIMEOUT_MS_DEFAULT);

const DISPLAY_CAPTURE_TIMEOUT: Duration = Duration::from_secs(5);

/// Hard ceiling on capture dimensions to avoid unbounded allocations.
const MAX_CAPTURE_DIM: u32 = 16384;

pub(crate) fn remaining_budget(deadline: Instant) -> Option<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|remaining| !remaining.is_zero())
}

// ── Displays ─────────────────────────────────────────────────────────────────

/// Bumped by macOS's display-reconfiguration callback.
static DISPLAY_RECONFIG_GENERATION: AtomicU64 = AtomicU64::new(0);

/// Changes whenever a display was added, removed or rearranged.
pub(crate) fn display_reconfig_generation() -> u64 {
    DISPLAY_RECONFIG_GENERATION.load(Ordering::Acquire)
}

unsafe extern "C" fn display_reconfiguration_callback(
    _display: core_graphics::display::CGDirectDisplayID,
    _flags: u32,
    _user_info: *const libc::c_void,
) {
    DISPLAY_RECONFIG_GENERATION.fetch_add(1, Ordering::AcqRel);
    crate::input::skylight::invalidate_space_cache();
    crate::events::note_displays();
}

/// Register for display changes, once per process.
pub(crate) fn ensure_display_reconfiguration_callback() -> bool {
    if !crate::session::has_graphic_access() {
        return false;
    }
    static REGISTERED: OnceLock<bool> = OnceLock::new();
    *REGISTERED.get_or_init(|| {
        // SAFETY: the callback makes no CoreGraphics call and never
        // dereferences `user_info`.
        let status = unsafe {
            core_graphics::display::CGDisplayRegisterReconfigurationCallback(
                display_reconfiguration_callback,
                std::ptr::null(),
            )
        };
        if status != 0 {
            tracing::debug!(status, "no display-reconfiguration callback");
        }
        status == 0
    })
}

#[cfg(test)]
pub(crate) fn trigger_display_reconfiguration_for_test() {
    // SAFETY: passing null user_info matches our registered callback contract.
    unsafe { display_reconfiguration_callback(1, 0, std::ptr::null()) };
}

/// One active display.
#[derive(Debug, Clone, PartialEq)]
struct Display {
    id: u32,
    frame: WindowBounds,
    /// Pixels per point of its mode; `None` when it reports no usable mode.
    scale: Option<f64>,
    is_main: bool,
    /// Shows a copy of another display.
    is_mirror: bool,
}

fn active_displays() -> Vec<Display> {
    use core_graphics::display::CGDisplay;

    let main = CGDisplay::main().id;
    let ids = CGDisplay::active_displays().unwrap_or_default();
    let display = |id| {
        let display = CGDisplay::new(id);
        let bounds = display.bounds();
        let scale = display
            .display_mode()
            .map(|mode| mode.pixel_width() as f64 / mode.width() as f64)
            .filter(|scale| scale.is_finite() && *scale > 0.0);
        Display {
            id,
            frame: WindowBounds {
                x: bounds.origin.x,
                y: bounds.origin.y,
                width: bounds.size.width,
                height: bounds.size.height,
            },
            scale,
            is_main: id == main,
            is_mirror: display.mirrors_display() != 0,
        }
    };
    ids.into_iter().map(display).collect()
}

/// `frame` in `display`'s own coordinates, if the display holds all of it.
fn local_to(display: &WindowBounds, frame: &WindowBounds) -> Option<WindowBounds> {
    let edges = |b: &WindowBounds| [b.x, b.y, b.x + b.width, b.y + b.height];
    let ([x, y, right, bottom], [dx, dy, dr, db]) = (edges(frame), edges(display));
    // Positive comparisons, so NaN and infinite bounds fail.
    let holds = x >= dx && y >= dy && right <= dr && bottom <= db;
    // At a huge origin the size is lost to rounding.
    let exact = right > x && bottom > y && right.is_finite() && bottom.is_finite();
    let fits = frame.width <= display.width && frame.height <= display.height;
    (holds && exact && fits).then(|| WindowBounds {
        x: x - dx,
        y: y - dy,
        ..frame.clone()
    })
}

/// The display to capture `frame` from: one that holds all of it, the main one
/// first, an original before a mirror, then the sharpest.
fn holding_display<'a>(
    displays: &'a [Display],
    frame: &WindowBounds,
) -> Option<(&'a Display, WindowBounds)> {
    let rank = |display: &Display| {
        let scale = display.scale.unwrap_or(1.0);
        (!display.is_main, display.is_mirror, -scale)
    };
    displays
        .iter()
        .filter_map(|display| Some((display, local_to(&display.frame, frame)?)))
        .min_by(|(a, _), (b, _)| {
            let ((am, ac, a_scale), (bm, bc, b_scale)) = (rank(a), rank(b));
            (am, ac)
                .cmp(&(bm, bc))
                .then(a_scale.total_cmp(&b_scale))
                .then(a.id.cmp(&b.id))
        })
}

/// Pixels per point a window at `bounds` is drawn with: that of the display
/// holding it, else the sharpest it touches, else the main one's.
fn scale_at(displays: &[Display], bounds: &WindowBounds) -> Option<f64> {
    if let Some((display, _)) = holding_display(displays, bounds) {
        return display.scale;
    }
    let sharpest = |mirrors: bool| {
        displays
            .iter()
            .filter(|d| mirrors || !d.is_mirror)
            .filter(|d| overlap_area(&d.frame, bounds) > 0.0)
            .filter_map(|d| d.scale)
            .max_by(f64::total_cmp)
    };
    sharpest(false)
        .or_else(|| sharpest(true))
        .or_else(|| displays.iter().find(|d| d.is_main)?.scale)
}

/// Pixels per point of the display a window is on.
pub(crate) fn window_display_scale(window: &WindowDescription) -> Option<f64> {
    scale_at(&active_displays(), &window.bounds)
}

/// Work out the native pixel size and scale (exactly 1.0 or 2.0) a capture of
/// `window` would have, without taking one.
///
/// `None` means "take the capture": the window is one whose capture size does
/// not follow from its bounds with certainty, or a capture would be refused
/// for a missing consent or Screen Recording grant. The capture then answers,
/// with its own error where it has one.
pub(crate) fn computed_window_size(window: &WindowDescription) -> Option<((u32, u32), f64)> {
    let size = computed_window_size_on(&active_displays(), window)?;
    // Attached sheets and child windows, and Open/Save panels, are the
    // surfaces a capture has shown as something other than their bounds
    // (#2237, #9254).
    let certain = refuse_without_direct_capture_consent().is_ok()
        && crate::permissions::status::screen_recording_granted_cached()
        && crate::input::skylight::query_window_parent(window.window_id) == Some(None)
        && crate::windows::on_current_space_for_description(window) != Some(false)
        && !crate::windows::is_open_save_panel(window);
    certain.then_some(size)
}

/// The size a cropped display capture of `window` has. `None` unless that is
/// certainly how it is captured: a visible normal-level window, wholly inside
/// the only display it touches, whose mode is exactly 1x or 2x.
fn computed_window_size_on(
    displays: &[Display],
    window: &WindowDescription,
) -> Option<((u32, u32), f64)> {
    if window.layer != 0 || window.alpha <= 0.0 || !window.is_on_screen {
        return None;
    }
    let (display, _) = holding_display(displays, &window.bounds)?;
    let touches = |d: &&Display| overlap_area(&d.frame, &window.bounds) > 0.0;
    let scale = display.scale.filter(|scale| [1.0, 2.0].contains(scale))?;
    if displays.iter().filter(touches).count() != 1 {
        return None;
    }
    Some((pixel_size(&window.bounds, scale).ok()?, scale))
}

/// `bounds` in whole pixels, each edge within `1..=MAX_CAPTURE_DIM`.
fn pixel_size(bounds: &WindowBounds, scale: f64) -> anyhow::Result<(u32, u32)> {
    let pixels = |points: f64| {
        let pixels = (points * scale).round();
        if !(1.0..=f64::from(MAX_CAPTURE_DIM)).contains(&pixels) {
            anyhow::bail!("capture edge {pixels} px is outside 1..={MAX_CAPTURE_DIM}");
        }
        Ok(pixels as u32)
    };
    Ok((pixels(bounds.width)?, pixels(bounds.height)?))
}

// ── Bounded system calls ─────────────────────────────────────────────────────

/// At most one ScreenCaptureKit window capture at a time. A call whose
/// completion never fires keeps its gate, and so costs one blocked thread
/// rather than one per capture.
static SCK_GATE: LazyLock<Arc<SingleFlight>> = LazyLock::new(gate);
/// The same for `SLSHWCaptureWindowList`.
static SKYLIGHT_GATE: LazyLock<Arc<SingleFlight>> = LazyLock::new(gate);
/// Displays have their own, so a window capture in flight never pushes a
/// desktop capture onto the fallback that cannot leave the overlay out.
static DISPLAY_GATE: LazyLock<Arc<SingleFlight>> = LazyLock::new(gate);

fn gate() -> Arc<SingleFlight> {
    Arc::new(SingleFlight::new(Duration::ZERO))
}

/// Why a backend has no picture.
#[derive(Debug)]
struct Failed {
    error: anyhow::Error,
    /// The system call did not return in time, or an earlier one still has not.
    blocked: bool,
}

impl From<anyhow::Error> for Failed {
    fn from(error: anyhow::Error) -> Self {
        Self {
            error,
            blocked: false,
        }
    }
}

impl Failed {
    fn blocked(reason: String) -> Self {
        Self {
            error: anyhow::anyhow!(reason),
            blocked: true,
        }
    }
}

/// Run a system call that may never return on its own thread, and wait for it
/// until `deadline`. A healthy call that is ahead in `gate` is waited for too.
/// `work` gets the flag that says nobody waits any more.
fn bounded<T: Send + 'static>(
    gate: &Arc<SingleFlight>,
    what: &'static str,
    deadline: Instant,
    work: impl FnOnce(&AtomicBool) -> anyhow::Result<T> + Clone + Send + 'static,
) -> Result<T, Failed> {
    const QUEUE_POLL: Duration = Duration::from_millis(5);
    let started = Instant::now();
    while let Some(budget) = remaining_budget(deadline) {
        let work = work.clone();
        let run = move |given_up: Arc<AtomicBool>| {
            objc2::rc::autoreleasepool(|_| work(&given_up)).map_err(Failed::from)
        };
        match gate.run("cua-capture", budget, run) {
            Ok(done) => return done,
            Err(Unanswered::Refused(Refusal::Busy {
                stalled: Some(since),
                ..
            })) => {
                return Err(Failed::blocked(format!(
                    "an earlier {what} capture is still blocked after {} ms",
                    since.elapsed().as_millis()
                )))
            }
            Err(Unanswered::Refused(_)) => std::thread::sleep(QUEUE_POLL.min(budget)),
            Err(Unanswered::TimedOut) => break,
            Err(Unanswered::NotStarted(error)) => {
                return Err(anyhow::anyhow!("{what} worker did not start: {error}").into())
            }
            Err(Unanswered::Lost) => {
                return Err(anyhow::anyhow!("{what} worker ended without a result").into())
            }
        }
    }
    Err(Failed::blocked(format!(
        "{what} capture timed out after {} ms",
        started.elapsed().as_millis()
    )))
}

// ── Window capture ───────────────────────────────────────────────────────────

/// A picture of a window, and the window as it was right after.
#[derive(Debug, Clone)]
pub(crate) struct CapturedWindow {
    pub(crate) image: CapturedImage,
    /// The window's size in pixels. Larger than `image` when ScreenCaptureKit
    /// already scaled that down; coordinate frames follow this size.
    pub(crate) native_size: (u32, u32),
    pub(crate) window: WindowDescription,
    pub(crate) backend: Backend,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Backend {
    ScreenCaptureKit,
    Screencapture,
    SkyLight,
}

impl Backend {
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::ScreenCaptureKit => "screencapturekit",
            Self::Screencapture => "screencapture",
            Self::SkyLight => "skylight",
        }
    }
}

/// Why no backend could show the window.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{reason}")]
pub(crate) struct CaptureFailure {
    pub(crate) reason: String,
    /// The deadline passed, so a retry with more time may work.
    pub(crate) timed_out: bool,
}

/// Capture a window at its native size.
pub(crate) fn screenshot_window_image(window_id: u32) -> anyhow::Result<CapturedImage> {
    let window = describe_window(window_id)
        .ok_or_else(|| anyhow::anyhow!("WindowServer lists no window id {window_id}"))?;
    let off_space = crate::windows::on_current_space_for_description(&window) == Some(false);
    let deadline = Instant::now() + DEFAULT_WINDOW_CAPTURE_TIMEOUT;
    Ok(screenshot_window_within(&window, deadline, off_space, 0)?.image)
}

/// Capture `window` before `deadline`, consent check included.
///
/// `max_dim` (`0`: native size) is the long-edge cap the caller will encode
/// with. ScreenCaptureKit may apply it on the GPU; the fallbacks leave it to
/// the encoder.
pub(crate) fn screenshot_window_within(
    window: &WindowDescription,
    deadline: Instant,
    off_space: bool,
    max_dim: u32,
) -> Result<CapturedWindow, CaptureFailure> {
    let consent_budget = remaining_budget(deadline).unwrap_or_default();
    if let Some(reason) = crate::capture_consent::capture_blocked_reason_within(consent_budget) {
        let timed_out = reason.starts_with(crate::capture_consent::CONSENT_UNREADABLE_CODE);
        return Err(CaptureFailure { reason, timed_out });
    }
    let started = Instant::now();
    let id = window.window_id;
    let sck = |until| {
        let window = window.clone();
        let shot = bounded(&SCK_GATE, "ScreenCaptureKit", until, move |given_up| {
            sck_window(window, max_dim, given_up)
        })?;
        CAPTURE_WARMUP.mark_ready(started.elapsed().as_millis() as u64);
        Ok(shot)
    };
    let shell = |until| {
        let id = id.to_string();
        // No sound, no shadow.
        let png = run_screencapture(&["-l", &id, "-x", "-o"], until)?;
        still_there(window, CapturedImage::Png(png), Backend::Screencapture)
    };
    let skylight = |until| {
        let window = window.clone();
        bounded(&SKYLIGHT_GATE, "SkyLight", until, move |_| {
            // Off-Space a clipped frame is refused here, so that the other
            // backends get a try. Elsewhere the caller checks it against the
            // live bounds and may take the picture again.
            skylight_window(&window, off_space)
        })
    };
    first_capture(id, off_space, deadline, sck, shell, skylight)
}

/// Ask the backends in the order that suits the window until one has a
/// picture.
///
/// Off-Space SkyLight leaves time for the others. Everywhere else
/// ScreenCaptureKit may use all of it: once it blocks, the others would only
/// add load to the same WindowServer, so nothing runs after that.
fn first_capture(
    window_id: u32,
    off_space: bool,
    deadline: Instant,
    sck: impl FnOnce(Instant) -> Result<CapturedWindow, Failed>,
    shell: impl FnOnce(Instant) -> Result<CapturedWindow, Failed>,
    skylight: impl FnOnce(Instant) -> Result<CapturedWindow, Failed>,
) -> Result<CapturedWindow, CaptureFailure> {
    type Attempt<'a> = Box<dyn FnOnce(Instant) -> Result<CapturedWindow, Failed> + 'a>;
    use Backend::{ScreenCaptureKit, Screencapture, SkyLight};
    let sck: (_, Attempt) = (ScreenCaptureKit, Box::new(sck));
    let shell: (_, Attempt) = (Screencapture, Box::new(shell));
    let skylight: (_, Attempt) = (SkyLight, Box::new(skylight));
    let order = if off_space {
        [skylight, sck, shell]
    } else {
        [sck, shell, skylight]
    };

    let mut errors = Vec::new();
    let mut timed_out = false;
    let last = order.len() - 1;
    for (at, (backend, attempt)) in order.into_iter().enumerate() {
        let Some(budget) = remaining_budget(deadline) else {
            timed_out = true;
            break;
        };
        let share = if at == last || (at == 0 && backend == ScreenCaptureKit) {
            budget
        } else {
            budget * 7 / 10
        };
        match attempt((Instant::now() + share).min(deadline)) {
            Ok(shot) if !shot.image.is_empty() => return Ok(shot),
            Ok(_) => errors.push(format!("{}: empty picture", backend.name())),
            Err(failed) => {
                errors.push(format!("{}: {:#}", backend.name(), failed.error));
                timed_out |= failed.blocked;
                if failed.blocked && backend == ScreenCaptureKit {
                    break;
                }
            }
        }
    }
    if timed_out {
        errors.push("capture deadline expired".into());
    }
    let errors = errors.join("; ");
    Err(CaptureFailure {
        reason: if off_space {
            format!("window {window_id} is on another Space; {errors}")
        } else {
            format!("window {window_id} capture failed: {errors}")
        },
        timed_out,
    })
}

/// Vouch for a picture taken by window id: the id still names a window of the
/// same process.
fn still_there(
    before: &WindowDescription,
    image: CapturedImage,
    backend: Backend,
) -> Result<CapturedWindow, Failed> {
    let id = before.window_id;
    let window = describe_window(id)
        .filter(|now| now.pid == before.pid)
        .ok_or_else(|| anyhow::anyhow!("window {id} closed while it was captured"))?;
    Ok(CapturedWindow {
        native_size: image.dimensions()?,
        image,
        window,
        backend,
    })
}

/// How ScreenCaptureKit is to capture one window.
struct WindowPlan {
    filter: SCContentFilter,
    native_size: (u32, u32),
    /// The window's place on its display when `filter` shows that display.
    source_rect: Option<CGRect>,
}

enum Shot {
    Frame(RgbaFrame, (u32, u32)),
    /// Every pixel is transparent.
    Blank,
    /// ScreenCaptureKit already saw another window than WindowServer did.
    Changed,
}

/// Capture through ScreenCaptureKit. A window that moves, resizes or changes
/// hands meanwhile is captured once more, then given up on.
fn sck_window(
    mut window: WindowDescription,
    max_dim: u32,
    given_up: &AtomicBool,
) -> anyhow::Result<CapturedWindow> {
    let id = window.window_id;
    for _ in 0..2 {
        let displays = active_displays();
        let mut shot = sck_shot(&window, &displays, true, max_dim, given_up)?;
        if matches!(shot, Shot::Blank) {
            // A display filter can come back empty for a window it should show.
            shot = sck_shot(&window, &displays, false, max_dim, given_up)?;
        }
        let now = describe_window(id)
            .ok_or_else(|| anyhow::anyhow!("window {id} closed while it was captured"))?;
        if same_surface(&window, &now) && active_displays() == displays {
            match shot {
                Shot::Frame(frame, native_size) => {
                    return Ok(CapturedWindow {
                        image: CapturedImage::Rgba(frame),
                        native_size,
                        window: now,
                        backend: Backend::ScreenCaptureKit,
                    })
                }
                Shot::Blank => anyhow::bail!("window {id} came back fully transparent"),
                Shot::Changed => {}
            }
        }
        window = now;
    }
    anyhow::bail!("window {id} kept changing while it was captured")
}

fn sck_shot(
    window: &WindowDescription,
    displays: &[Display],
    crop: bool,
    max_dim: u32,
    given_up: &AtomicBool,
) -> anyhow::Result<Shot> {
    let Some(plan) = window_plan(window, displays, crop)? else {
        return Ok(Shot::Changed);
    };
    if given_up.load(Ordering::Acquire) {
        anyhow::bail!("nobody waits for window {} any more", window.window_id);
    }
    let config = window_output(plan.native_size, plan.source_rect, max_dim);
    let (frame, native_size) = capture_frame(&plan.filter, &config, plan.native_size)?;
    if frame.rgba.chunks_exact(4).all(|pixel| pixel[3] == 0) {
        return Ok(Shot::Blank);
    }
    Ok(Shot::Frame(frame, native_size))
}

/// Whether a picture of `before` also shows `now`.
fn same_surface(before: &WindowDescription, now: &WindowDescription) -> bool {
    let key = |w: &WindowDescription| (w.window_id, w.pid, w.layer, w.is_on_screen);
    key(before) == key(now) && before.bounds == now.bounds
}

/// Plan the capture of `window`: with `crop`, out of the display that holds it
/// where one does, else on its own. `None` when ScreenCaptureKit lists another
/// window under its id than WindowServer did.
///
/// A window filter composites an attached sheet's parent into the sheet's
/// bounds (#9254), so a visible window is cut out of a display filter that
/// shows nothing else.
fn window_plan(
    window: &WindowDescription,
    displays: &[Display],
    crop: bool,
) -> anyhow::Result<Option<WindowPlan>> {
    let id = window.window_id;
    let place = (crop && window.is_on_screen)
        .then(|| holding_display(displays, &window.bounds))
        .flatten();
    let find = |content: &SCShareableContent| {
        let mut windows = content.windows().into_iter();
        windows.find(|listed| listed.window_id() == id)
    };
    // The short list costs less, but a window filter built from it covers only
    // the part of the window that is on a display.
    let mut content = shareable_content(place.is_some() && window.layer >= 0)?;
    let mut listed = find(&content);
    if listed.is_none() && place.is_some() {
        content = shareable_content(false)?;
        listed = find(&content);
    }
    let listed = listed.ok_or_else(|| {
        anyhow::anyhow!("window {id} is not in shareable content (closed or not capturable)")
    })?;
    if !describes(&listed, window) {
        return Ok(None);
    }

    if let Some((on, local)) = place {
        let mut listed_displays = content.displays().into_iter();
        if let Some(display) = listed_displays.find(|display| display.display_id() == on.id) {
            let mut filter = SCContentFilter::create()
                .with_display(&display)
                .with_including_windows(&[&listed])
                .build();
            filter.set_include_menu_bar(false);
            let scale = f64::from(filter.point_pixel_scale());
            return Ok(Some(WindowPlan {
                filter,
                native_size: pixel_size(&window.bounds, scale)?,
                source_rect: Some(CGRect::new(local.x, local.y, local.width, local.height)),
            }));
        }
    }
    let filter = SCContentFilter::create().with_window(&listed).build();
    let area = own_filter_area(&window.bounds, filter.content_rect())?;
    let scale = f64::from(filter.point_pixel_scale());
    Ok(Some(WindowPlan {
        filter,
        native_size: pixel_size(&area, scale)?,
        source_rect: None,
    }))
}

fn shareable_content(visible_only: bool) -> anyhow::Result<SCShareableContent> {
    let content = if visible_only {
        SCShareableContent::create()
            .with_exclude_desktop_windows(true)
            .with_on_screen_windows_only(true)
            .get()
    } else {
        SCShareableContent::get()
    };
    content.map_err(|e| anyhow::anyhow!("SCShareableContent::get failed: {e}"))
}

fn describes(listed: &SCWindow, window: &WindowDescription) -> bool {
    listed
        .owning_application()
        .is_some_and(|app| app.process_id() == window.pid)
        && listed.window_layer() == window.layer
        && listed.is_on_screen() == window.is_on_screen
        && bounds_of(listed.frame()) == window.bounds
}

fn bounds_of(rect: CGRect) -> WindowBounds {
    WindowBounds {
        x: rect.origin.x,
        y: rect.origin.y,
        width: rect.size.width,
        height: rect.size.height,
    }
}

/// The area a window filter captures. One that is not the size of the window
/// shows a crop of it or another surface, so it is refused.
fn own_filter_area(window: &WindowBounds, content: CGRect) -> anyhow::Result<WindowBounds> {
    let content = bounds_of(content);
    let usable = |edge: f64| edge.is_finite() && edge > 0.0;
    if !usable(content.width) || !usable(content.height) {
        return Ok(window.clone());
    }
    let same = |a: f64, b: f64| (a - b).abs() <= 1.0;
    if !same(content.width, window.width) || !same(content.height, window.height) {
        anyhow::bail!(
            "the filter covers {:.2}x{:.2} pt but the window is {:.2}x{:.2} pt",
            content.width,
            content.height,
            window.width,
            window.height
        );
    }
    Ok(content)
}

/// A picture of `size` pixels without the hardware pointer. ScreenCaptureKit
/// draws the pointer by default and widens a window's area to take it in, so
/// the window would come back scaled and offset inside its own bounds.
fn output(size: (u32, u32)) -> SCStreamConfiguration {
    SCStreamConfiguration::new()
        .with_width(size.0)
        .with_height(size.1)
        .with_shows_cursor(false)
}

/// The output for a window of `native_size` that will be encoded with
/// `max_dim`. Only an exact source rect can be scaled on the GPU: stretched
/// over the size the encoder would pick, every pixel maps back to the window
/// as after that resize.
fn window_output(
    native_size: (u32, u32),
    source_rect: Option<CGRect>,
    max_dim: u32,
) -> SCStreamConfiguration {
    match source_rect {
        Some(rect) => scaled_output(native_size, max_dim).with_source_rect(rect),
        None => output(native_size),
    }
}

fn scaled_output(native_size: (u32, u32), max_dim: u32) -> SCStreamConfiguration {
    let size = capped_dimensions(native_size.0, native_size.1, max_dim);
    let config = output(size);
    if size == native_size {
        config
    } else {
        config.with_preserves_aspect_ratio(false)
    }
}

/// One frame, and the native size behind it: `native_size` when the frame came
/// back as requested, else its own.
fn capture_frame(
    filter: &SCContentFilter,
    config: &SCStreamConfiguration,
    native_size: (u32, u32),
) -> anyhow::Result<(RgbaFrame, (u32, u32))> {
    let image = SCScreenshotManager::capture_image(filter, config)
        .map_err(|e| anyhow::anyhow!("SCScreenshotManager::capture_image failed: {e}"))?;
    let frame = premultiplied_rgba(image.as_ptr(), image.width(), image.height())?;
    let delivered = (frame.width, frame.height);
    let as_requested = delivered == (config.width(), config.height());
    Ok((frame, if as_requested { native_size } else { delivered }))
}

/// Capture a window's backing store through SkyLight. With `check_size`, a
/// frame that does not cover the window's bounds is refused.
fn skylight_window(window: &WindowDescription, check_size: bool) -> anyhow::Result<CapturedWindow> {
    let id = window.window_id;
    let image = crate::input::skylight::hw_capture_window(id)
        .ok_or_else(|| anyhow::anyhow!("SLSHWCaptureWindowList returned no image"))?;
    if check_size {
        let (width, height) = checked_dimensions(image.width(), image.height())?;
        crate::tools::px_frame::validate_capture_frame(id, &window.bounds, width, height)
            .map_err(|error| anyhow::anyhow!("clipped or incoherent frame: {error:?}"))?;
    }
    let frame = straight_rgba(&image)?;
    still_there(window, CapturedImage::Rgba(frame), Backend::SkyLight)
        .map_err(|failed| failed.error)
}

// ── Pixels ───────────────────────────────────────────────────────────────────

fn checked_dimensions(width: usize, height: usize) -> anyhow::Result<(u32, u32)> {
    let checked = |edge: usize| {
        u32::try_from(edge)
            .ok()
            .filter(|edge| (1..=MAX_CAPTURE_DIM).contains(edge))
            .ok_or_else(|| anyhow::anyhow!("image edge {edge} is outside 1..={MAX_CAPTURE_DIM}"))
    };
    Ok((checked(width)?, checked(height)?))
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

/// Convert a live `CGImageRef` of `width`x`height` in any pixel layout to
/// tightly packed premultiplied RGBA8 in device RGB, through vImage.
///
/// Drawing the image into a bitmap context yields the same bytes, but
/// CoreGraphics then keeps its own copy of the pixels in a cache it expects
/// to be purgeable. On Apple silicon the allocator can place that copy in a
/// block the process freed earlier, which cannot be made purgeable, so every
/// large capture stays resident until the system runs short of memory.
fn premultiplied_rgba(
    image: *const std::ffi::c_void,
    width: usize,
    height: usize,
) -> anyhow::Result<RgbaFrame> {
    use core_graphics::base::kCGImageAlphaPremultipliedLast;
    use core_graphics::color_space::CGColorSpace;
    use foreign_types::ForeignType;

    let (width, height) = checked_dimensions(width, height)?;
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
        anyhow::bail!("vImageBuffer_InitWithCGImage failed with status {status}");
    }
    Ok(RgbaFrame {
        width,
        height,
        rgba,
    })
}

/// Read a CoreGraphics image as straight-alpha RGBA8. A fully transparent one
/// is what WindowServer hands back for a window with no backing store.
fn straight_rgba(image: &core_graphics::image::CGImage) -> anyhow::Result<RgbaFrame> {
    use foreign_types::ForeignType;

    let mut frame = premultiplied_rgba(image.as_ptr().cast(), image.width(), image.height())?;
    let mut visible = false;
    for pixel in frame.rgba.chunks_exact_mut(4) {
        let alpha = u16::from(pixel[3]);
        visible |= alpha > 0;
        if (1..255).contains(&alpha) {
            for channel in &mut pixel[..3] {
                *channel = ((u16::from(*channel) * 255 + alpha / 2) / alpha).min(255) as u8;
            }
        }
    }
    if !visible {
        anyhow::bail!("the picture is fully transparent (no window content)");
    }
    Ok(frame)
}

// ── screencapture ────────────────────────────────────────────────────────────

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
        cua_driver_core::embedded_mode() || HOST_OWNED_RUNTIME.load(Ordering::Relaxed),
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

/// A directory only this user can read, removed with everything in it.
struct PrivateDir(std::path::PathBuf);

impl PrivateDir {
    fn new() -> std::io::Result<Self> {
        use std::os::unix::fs::DirBuilderExt;
        let name = format!("cua-driver-rs-capture-{}", uuid::Uuid::new_v4());
        let path = std::env::temp_dir().join(name);
        std::fs::DirBuilder::new().mode(0o700).create(&path)?;
        Ok(Self(path))
    }
}

impl Drop for PrivateDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The PNG `screencapture` writes for `args`, unless the host turned the tool
/// off. It is killed at `deadline`.
fn run_screencapture(args: &[&str], deadline: Instant) -> Result<Vec<u8>, Failed> {
    if screencapture_disabled() {
        return Err(anyhow::anyhow!(
            "screencapture is off for this driver (embedded hosts by default, or \
             {DISABLE_SCREENCAPTURE_ENV}=1)"
        )
        .into());
    }
    let mut command = Command::new(SCREENCAPTURE);
    command.args(args);
    run_capture_tool(command, deadline)
}

fn run_capture_tool(mut command: Command, deadline: Instant) -> Result<Vec<u8>, Failed> {
    use std::process::Stdio;
    let io = |error: std::io::Error| Failed::from(anyhow::Error::from(error));

    let dir = PrivateDir::new().map_err(io)?;
    let (picture, log) = (dir.0.join("capture.png"), dir.0.join("stderr.txt"));
    let stderr = std::fs::File::create(&log).map_err(io)?;
    let mut child = command
        .arg(&picture)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(stderr)
        .spawn()
        .map_err(io)?;
    let poll = Duration::from_millis(10);
    let status = cua_driver_core::process::wait_or_kill(&mut child, deadline, poll)
        .map_err(io)?
        .ok_or_else(|| Failed::blocked("screencapture timed out".into()))?;
    if !status.success() {
        let log = std::fs::read(&log).unwrap_or_default();
        let log = String::from_utf8_lossy(&log[..log.len().min(16 * 1024)]);
        return Err(anyhow::anyhow!("screencapture: {status} {}", log.trim()).into());
    }
    std::fs::read(&picture).map_err(io)
}

// ── Display capture ──────────────────────────────────────────────────────────

/// Name reported in `agent_overlay_capture.method` for the macOS mechanism.
pub const OVERLAY_EXCLUSION_METHOD: &str = "screencapturekit_excluding_windows";

/// Main-display pixels, possibly scaled down by ScreenCaptureKit, with the
/// size of the display before that.
#[derive(Debug)]
pub struct CapturedDisplay {
    pub image: CapturedImage,
    pub native_size: (u32, u32),
}

/// The main display with every window on it.
pub(crate) fn screenshot_display_image() -> anyhow::Result<CapturedImage> {
    Ok(capture_main_display(0)?.image)
}

/// `screencapture` cannot scale, so its picture stays native and the encoder
/// applies the cap.
fn capture_main_display(max_dim: u32) -> anyhow::Result<CapturedDisplay> {
    refuse_without_direct_capture_consent()?;
    if screencapture_disabled() {
        return sck_display(None, max_dim);
    }
    let deadline = Instant::now() + DISPLAY_CAPTURE_TIMEOUT;
    let image = CapturedImage::Png(run_screencapture(&["-x"], deadline).map_err(|f| f.error)?);
    Ok(CapturedDisplay {
        native_size: image.dimensions()?,
        image,
    })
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

/// Capture the main display for the agent without the driver's cursor
/// overlay, and report how that went.
///
/// ScreenCaptureKit scales the frame down to `max_dim` (`0`: native size) on
/// the GPU, to the size the encoder would resize to.
///
/// `screencapture` cannot leave a window out and costs a process and a file,
/// so it is only the fallback when ScreenCaptureKit fails.
pub fn screenshot_display_image_excluding_overlay(
    max_dim: u32,
) -> anyhow::Result<(
    CapturedDisplay,
    cursor_overlay::capture_exclusion::AgentOverlayCapture,
)> {
    refuse_without_direct_capture_consent()?;
    crate::display_awake::wake_for_capture()?;
    capture_display_excluding(
        &OverlayExcluder,
        screencapture_disabled(),
        |overlay| sck_display(overlay, max_dim),
        || capture_main_display(max_dim),
    )
}

fn capture_display_excluding(
    excluder: &impl cursor_overlay::capture_exclusion::OverlayCaptureExcluder<Hidden = u32>,
    fallback_is_the_same: bool,
    sck: impl FnOnce(Option<u32>) -> anyhow::Result<CapturedDisplay>,
    everything: impl FnOnce() -> anyhow::Result<CapturedDisplay>,
) -> anyhow::Result<(
    CapturedDisplay,
    cursor_overlay::capture_exclusion::AgentOverlayCapture,
)> {
    use cursor_overlay::capture_exclusion::{capture_excluding_overlays, ResidualCheck};
    capture_excluding_overlays(excluder, |overlay| {
        let error = match sck(overlay.copied()) {
            Ok(display) => return Ok((display, ResidualCheck::Clean)),
            Err(error) => error,
        };
        tracing::warn!("ScreenCaptureKit display capture failed: {error:#}");
        if overlay.is_none() {
            // With `screencapture` off the fallback is this same capture.
            if fallback_is_the_same {
                return Err(error);
            }
            return Ok((everything()?, ResidualCheck::Clean));
        }
        let reason = format!(
            "ScreenCaptureKit could not capture the display without the overlay window \
             ({error:#}); the full-display fallback includes every on-screen window"
        );
        Ok((everything()?, ResidualCheck::Residual { reason }))
    })
}

/// The main display through ScreenCaptureKit, without the window `excluded`.
fn sck_display(excluded: Option<u32>, max_dim: u32) -> anyhow::Result<CapturedDisplay> {
    let deadline = Instant::now() + DISPLAY_CAPTURE_TIMEOUT;
    bounded(&DISPLAY_GATE, "ScreenCaptureKit", deadline, move |_| {
        main_display_frame(excluded, max_dim)
    })
    .map_err(|failed| failed.error)
}

/// `SCScreenshotManager.captureImage(in:)` would skip the shareable-content
/// query, but macOS keeps the `CGImage` and `IOSurface` of every call alive
/// for the life of the process.
fn main_display_frame(excluded: Option<u32>, max_dim: u32) -> anyhow::Result<CapturedDisplay> {
    let content = shareable_content(false)?;
    let main = core_graphics::display::CGDisplay::main().id;
    let mut displays = content.displays().into_iter();
    let display = displays
        .find(|display| display.display_id() == main)
        .ok_or_else(|| anyhow::anyhow!("ScreenCaptureKit does not list display {main}"))?;
    let overlay = excluded
        .map(|id| {
            let own = describe_window(id)
                .is_some_and(|window| u32::try_from(window.pid) == Ok(std::process::id()));
            if !own {
                anyhow::bail!("overlay window {id} is not owned by this process");
            }
            let mut windows = content.windows().into_iter();
            windows
                .find(|window| window.window_id() == id)
                .ok_or_else(|| anyhow::anyhow!("ScreenCaptureKit does not list overlay {id}"))
        })
        .transpose()?;
    let excluded: Vec<&SCWindow> = overlay.iter().collect();
    let mut filter = SCContentFilter::create()
        .with_display(&display)
        .with_excluding_windows(&excluded)
        .build();
    // `screencapture` includes the menu bar; keep the same image.
    filter.set_include_menu_bar(true);

    let scale = f64::from(filter.point_pixel_scale());
    let area = bounds_of(filter.content_rect());
    let native_size =
        pixel_size(&area, scale).or_else(|_| pixel_size(&bounds_of(display.frame()), scale))?;
    let config = scaled_output(native_size, max_dim);
    let (frame, native_size) = capture_frame(&filter, &config, native_size)?;
    Ok(CapturedDisplay {
        image: CapturedImage::Rgba(frame),
        native_size,
    })
}

// ── Consent and warm-up ──────────────────────────────────────────────────────

/// Skip an implicit capture that would make macOS show its one-time
/// direct-capture consent over the user's window (CUA-1792).
pub(crate) fn refuse_without_direct_capture_consent() -> anyhow::Result<()> {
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
    if crate::display_awake::wake_for_capture().is_err() {
        return false;
    }
    let display = shareable_content(false)
        .ok()
        .and_then(|content| content.displays().into_iter().next());
    let Some(display) = display else {
        return false;
    };
    let filter = SCContentFilter::create()
        .with_display(&display)
        .with_excluding_windows(&[])
        .build();
    SCScreenshotManager::capture_image(&filter, &output((16, 16))).is_ok()
}

/// Whether ScreenCaptureKit has delivered a frame in this process: what
/// `health_report` says, and what keeps the start-up probe from running twice.
static CAPTURE_WARMUP: CaptureWarmup = CaptureWarmup::new();

/// Never starts a capture.
pub fn capture_readiness() -> cua_driver_core::health_report::CaptureReadiness {
    CAPTURE_WARMUP.readiness()
}

/// Take a first frame in the background when Screen Recording is granted and
/// direct capture consent is already recorded, so that no prompt is shown.
/// Does nothing while one is under way or once a capture worked.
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
    let probe = || {
        let deadline = Instant::now() + Duration::from_secs(10);
        match bounded(&SCK_GATE, "ScreenCaptureKit", deadline, |_| {
            Ok(capture_probe_frame())
        }) {
            Ok(ready) => Ok(ready),
            Err(failed) if failed.blocked => Err("probe_timed_out"),
            Err(_) => Err("probe_failed"),
        }
    };
    let _ = CAPTURE_WARMUP.start("cua-sck-warmup", blocked, probe);
}

#[cfg(test)]
#[path = "capture_tests.rs"]
mod tests;
