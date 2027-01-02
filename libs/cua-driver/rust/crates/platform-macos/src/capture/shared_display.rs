// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Window-crop fast path backed by a trusted, pre-captured main-display PNG.
//!
//! When a macOS daemon running on a custom socket receives a `get_window_state`
//! request paired with a root-owned, non-writable staged PNG located inside a
//! subdirectory of the socket directory, an unoccluded, normal-layer window
//! wholly on the main display can be cropped directly from that frame instead
//! of triggering a duplicate ScreenCaptureKit capture.
//!
//! Any mismatch, occlusion, non-main display placement, off-space window,
//! parent/panel attachment, unsafe path/ownership, decode error, or concurrent
//! window change returns `Err(SkipReason)` so the caller records a skipped
//! `ShotAttempt` and falls through cleanly to the standard native capture route.
//! A timeout is the exception: it means WindowServer did not answer the crop's
//! metadata lookups within the whole capture deadline, so the capture ends
//! instead of adding native captures against the same saturated WindowServer.
//!
//! A caller may also send `display_frame_info`: the display geometry and the
//! front-to-back on-screen window list it saw when it captured the frame. When
//! that metadata validates (see [`caller_metadata`]), the crop takes the main
//! display's frame and scale from it instead of the live display list, and
//! takes the occlusion snapshot from its window list instead of a fresh
//! WindowServer scan. The checks themselves do not change: the target must
//! still match `seen` in that snapshot and nothing in front of it may cover
//! it. The snapshot then describes the exact moment the staged pixels show,
//! which is what the crop needs to prove. Without usable metadata the crop
//! asks WindowServer exactly as before.

use super::{displays, parent, sck};
use crate::{
    event_cache::{jittered_observer_ttl, Bounded, GaveUp, KeyedSingleFlight},
    permissions::dock::Screen,
    windows::{
        all_descriptions, executable_for_pid, is_description_indicator_shaped,
        is_open_save_panel_for_request_within, is_visible_window,
        on_screen_descriptions_since_within, window_sharing_indicator_ids_in, PanelCheckMeta,
        WindowBounds, WindowDescription, DOCK_WINDOW_LAYER,
    },
};
use cua_driver_core::{
    display_frame_info::DisplayFrameInfo,
    image_utils::RgbaFrame,
    os::{backing_scale, AttemptOutcome, RawCapture, ShotAttempt},
    single_flight::{Refusal as Turned, SingleFlight, Unanswered},
    tool_schema::CAPTURE_TIMEOUT_MS_DEFAULT,
};
#[cfg(test)]
use image::ImageFormat;
use std::{
    cell::OnceCell,
    collections::HashSet,
    ffi::CString,
    fmt,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::ffi::OsStrExt,
    },
    path::{Component, Path},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, LazyLock, Mutex, MutexGuard, Once, OnceLock,
    },
    time::{Duration, Instant},
};

/// Published backend name reported in [`ShotAttempt::backend`].
pub(super) const BACKEND_NAME: &str = "shared_display";

/// Upper bound on accepted staged display-frame PNG files (32 MiB).
const MAX_DISPLAY_FRAME_BYTES: usize = 32 * 1024 * 1024;
/// Required owner UID for a staged display-frame file and its intermediate
/// directories beneath the daemon socket directory.
pub(super) const REQUIRED_OWNER_UID: u32 = 0;
/// Canonical executable path of macOS's Dock process.
const DOCK_EXECUTABLE_PATH: &str = "/System/Library/CoreServices/Dock.app/Contents/MacOS/Dock";
/// `kCGWindowOwnerName` and `kCGWindowName` of macOS's full-display Dock
/// backing window.
const DOCK_WINDOW_NAME: &str = "Dock";
/// Safety TTL for the cached primary display's `NSScreen` geometry when
/// `NSApplicationDidChangeScreenParametersNotification` cannot be relied upon
/// (for example without an active AppKit `[NSApp run]` or host-owned `NSApp`
/// event loop, such as bare `CFRunLoopRun` in `--no-overlay` mode, even if
/// `NSApp` was previously initialized by a modal panel).
const VISIBLE_FRAME_CACHE_TTL: Duration = Duration::from_secs(5);
/// Observer-backed TTL when display-reconfiguration, workspace, Space,
/// screen-lock, and `NSApplicationDidChangeScreenParametersNotification`
/// observers are installed and an active AppKit `[NSApp run]` or host-owned
/// `NSApp` event loop is running without a stalled main queue (matching the
/// active-display, Space, and window-parent caches).
const VISIBLE_FRAME_CACHE_OBSERVER_TTL: Duration = Duration::from_secs(300);
/// How long a crop worker may stay blocked after its caller gave up before
/// later crops stop queueing behind it: one default capture deadline. A
/// WindowServer call that has not answered for that long is wedged rather
/// than slow, so waiting cannot help and native capture is tried instead.
const WEDGED_WORKER_AFTER: Duration = Duration::from_millis(CAPTURE_TIMEOUT_MS_DEFAULT);
/// Duration threshold above which `shared_display` includes per-step timing
/// details in [`ShotAttempt::detail`]. Timeouts always include them.
const SLOW_STEP_TIMING_THRESHOLD_MS: u64 = 500;
/// Maximum wait when reading the main screen's `visibleFrame` on thread 0 on a
/// cache miss (always clamped to the caller's remaining deadline).
const VISIBLE_FRAME_MAX_WAIT: Duration = Duration::from_secs(2);
/// Maximum wait for the Open/Save panel check during a staged display-frame
/// crop (always clamped to the caller's remaining capture deadline).
///
/// The panel check talks to LaunchServices (`GetProcessForPID`) and the panel
/// service's own WindowServer connection, which can stall independently of the
/// main window-capture path (for example during concurrent app launches or
/// behind an earlier stalled probe). When this sub-budget expires while outer
/// capture budget remains, the crop fails closed with
/// [`SkipReason::PanelCheckTimedOut`] and hands the remaining budget to native
/// capture (mirroring [`VISIBLE_FRAME_MAX_WAIT`]) instead of burning the entire
/// capture deadline. When `display_frame_info` satisfies `displays`/`winlist`
/// and `parent` is cached, `CropStep::Panel` is the only WindowServer RPC in
/// `shared_display`, so that handoff relies on the native capture single-flight
/// gates and `route_recording` skipping `screencapture` on SCK stall/timeout.
const PANEL_CHECK_MAX_WAIT: Duration = Duration::from_secs(1);
/// Coordinate tolerance (points) when matching the full-display Dock backing
/// window or `NSScreen.frame` against `CGDisplayBounds`.
const FRAME_MATCH_EPSILON: f64 = 0.5;

/// Why the staged display-frame fast path declined a capture request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SkipReason {
    OffSpace,
    NonNormalLayer,
    OffScreen,
    Transparent,
    NotContainedInDisplay,
    NotMainDisplay,
    HasParent,
    OpenSavePanel,
    PanelCheckTimedOut,
    Occluded(OcclusionReason),
    InvalidFrame,
    ScaleMismatch,
    Stale,
    TimedOut,
    WorkerStalled,
    WorkerFailed,
}

/// What prevented proving the target window visually unoccluded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum OcclusionReason {
    /// Another visible window at `layer >= 0` intersected the target bounds.
    Window { layer: i32 },
    /// Target extended outside the main display's visible frame while the Dock's
    /// full-display backing window was on screen (so the Dock bar may overlap it).
    DockStrip,
    /// The Dock's full-display backing window was on screen and the main
    /// display's visible frame could not be read to prove clearance.
    DockVisibleFrameUnavailable,
}

impl fmt::Display for SkipReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OffSpace => f.write_str("off_space"),
            Self::NonNormalLayer => f.write_str("non_normal_layer"),
            Self::OffScreen => f.write_str("off_screen"),
            Self::Transparent => f.write_str("transparent"),
            Self::NotContainedInDisplay => f.write_str("not_contained_in_display"),
            Self::NotMainDisplay => f.write_str("not_main_display"),
            Self::HasParent => f.write_str("has_parent"),
            Self::OpenSavePanel => f.write_str("open_save_panel"),
            Self::PanelCheckTimedOut => f.write_str("panel_check_timed_out"),
            Self::Occluded(OcclusionReason::Window { layer }) => {
                write!(f, "occluded: layer {layer}")
            }
            Self::Occluded(OcclusionReason::DockStrip) => f.write_str("occluded: dock"),
            Self::Occluded(OcclusionReason::DockVisibleFrameUnavailable) => {
                f.write_str("occluded: dock_visible_frame_unavailable")
            }
            Self::InvalidFrame => f.write_str("invalid_frame"),
            Self::ScaleMismatch => f.write_str("scale_mismatch"),
            Self::Stale => f.write_str("stale"),
            Self::TimedOut => f.write_str("timed_out"),
            Self::WorkerStalled => f.write_str("worker_stalled"),
            Self::WorkerFailed => f.write_str("worker_failed"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CropStep {
    Displays,
    Parent,
    Panel,
    Winlist,
    Dock,
    ReadCrop,
    Verify,
}

impl CropStep {
    const fn name(self) -> &'static str {
        match self {
            Self::Displays => "displays",
            Self::Parent => "parent",
            Self::Panel => "panel",
            Self::Winlist => "winlist",
            Self::Dock => "dock",
            Self::ReadCrop => "read_crop",
            Self::Verify => "verify",
        }
    }
}

/// Per-step durations collected while executing [`try_crop_window_with`].
///
/// Snapshot safely from the caller thread even when the worker is still blocked
/// inside a WindowServer call after hitting its deadline; in that case
/// `active` names the in-flight step and its elapsed time up to the snapshot is
/// included in its `*_ms` field.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct StepTimings {
    displays_ms: u64,
    parent_ms: u64,
    panel_ms: u64,
    winlist_ms: u64,
    dock_ms: u64,
    read_crop_ms: u64,
    verify_ms: u64,
    panel: Option<PanelCheckMeta>,
    active: Option<CropStep>,
}

impl StepTimings {
    fn add_step(&mut self, step: CropStep, ms: u64) {
        let slot = match step {
            CropStep::Displays => &mut self.displays_ms,
            CropStep::Parent => &mut self.parent_ms,
            CropStep::Panel => &mut self.panel_ms,
            CropStep::Winlist => &mut self.winlist_ms,
            CropStep::Dock => &mut self.dock_ms,
            CropStep::ReadCrop => &mut self.read_crop_ms,
            CropStep::Verify => &mut self.verify_ms,
        };
        *slot = slot.saturating_add(ms);
    }

    fn format_summary(self) -> String {
        use std::fmt::Write as _;

        let mut summary = format!(
            "displays_ms={} parent_ms={} panel_ms={} winlist_ms={} dock_ms={} read_crop_ms={} verify_ms={}",
            self.displays_ms,
            self.parent_ms,
            self.panel_ms,
            self.winlist_ms,
            self.dock_ms,
            self.read_crop_ms,
            self.verify_ms,
        );
        if let Some(panel) = self.panel {
            let _ = write!(
                summary,
                " panel_src={} panel_services={} fence_miss={} probe_ms={}",
                panel.source.as_str(),
                panel.services,
                u8::from(panel.fence_miss),
                panel.probe_ms,
            );
        }
        if let Some(step) = self.active {
            let _ = write!(summary, " active={}", step.name());
        }
        summary
    }
}

#[derive(Default)]
struct StepTrackerState {
    timings: StepTimings,
    active: Option<(CropStep, Instant)>,
}

#[derive(Default)]
struct StepTracker {
    state: Mutex<StepTrackerState>,
}

fn duration_ms(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

impl StepTracker {
    fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, StepTrackerState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn enter(&self, step: CropStep, now: Instant) {
        self.lock().active = Some((step, now));
    }

    fn leave(&self, step: CropStep, now: Instant) {
        let mut state = self.lock();
        if let Some((active, started)) = state.active {
            if active == step {
                state.active = None;
                let elapsed = duration_ms(now.saturating_duration_since(started));
                state.timings.add_step(step, elapsed);
            }
        }
    }

    fn set_panel_meta(&self, meta: PanelCheckMeta) {
        self.lock().timings.panel = Some(meta);
    }

    fn snapshot(&self, now: Instant) -> StepTimings {
        let state = self.lock();
        let mut timings = state.timings;
        if let Some((step, started)) = state.active {
            let elapsed = duration_ms(now.saturating_duration_since(started));
            timings.add_step(step, elapsed);
            timings.active = Some(step);
        }
        timings
    }
}

fn time_step<R>(
    tracker: &StepTracker,
    step: CropStep,
    now: &impl Fn() -> Instant,
    f: impl FnOnce() -> R,
) -> R {
    tracker.enter(step, now());
    let result = f();
    tracker.leave(step, now());
    result
}

/// Build the diagnostic [`ShotAttempt`] recorded when [`try_crop_window`]
/// succeeds. Per-step timing details are included only when `ms` exceeds
/// [`SLOW_STEP_TIMING_THRESHOLD_MS`] so fast captures keep `detail` omitted.
pub(super) fn ok_attempt(ms: u64, timings: &StepTimings) -> ShotAttempt {
    let detail = (ms > SLOW_STEP_TIMING_THRESHOLD_MS).then(|| timings.format_summary());
    ShotAttempt {
        backend: BACKEND_NAME,
        ms,
        outcome: AttemptOutcome::Ok,
        retake: false,
        detail,
    }
}

/// Build the diagnostic [`ShotAttempt`] recorded when [`try_crop_window`]
/// declines a staged display frame, attaching per-step timings when `ms`
/// exceeds [`SLOW_STEP_TIMING_THRESHOLD_MS`] or `reason` is
/// [`SkipReason::TimedOut`] or [`SkipReason::PanelCheckTimedOut`].
pub(super) fn skip_attempt_with_timings(
    reason: SkipReason,
    ms: u64,
    timings: Option<&StepTimings>,
) -> ShotAttempt {
    let outcome = match reason {
        SkipReason::TimedOut => AttemptOutcome::SkippedBudget,
        SkipReason::WorkerStalled => AttemptOutcome::Stalled,
        SkipReason::WorkerFailed => AttemptOutcome::Error,
        _ => AttemptOutcome::Skipped,
    };
    let detail = match timings {
        Some(timings)
            if matches!(
                reason,
                SkipReason::TimedOut | SkipReason::PanelCheckTimedOut
            ) || ms > SLOW_STEP_TIMING_THRESHOLD_MS =>
        {
            format!("{reason} ({})", timings.format_summary())
        }
        _ => reason.to_string(),
    };
    ShotAttempt {
        backend: BACKEND_NAME,
        ms,
        outcome,
        retake: false,
        detail: Some(detail),
    }
}

/// Build the diagnostic [`ShotAttempt`] recorded when [`try_crop_window`]
/// declines a staged display frame without per-step timing details.
#[cfg(test)]
pub(super) fn skip_attempt(reason: SkipReason, ms: u64) -> ShotAttempt {
    skip_attempt_with_timings(reason, ms, None)
}

fn check_deadline(now: Instant, deadline: Instant) -> Result<(), SkipReason> {
    if now >= deadline {
        Err(SkipReason::TimedOut)
    } else {
        Ok(())
    }
}

fn shared_display_gate() -> &'static Arc<SingleFlight> {
    static GATE: LazyLock<Arc<SingleFlight>> =
        LazyLock::new(|| Arc::new(SingleFlight::new(Duration::ZERO)));
    &GATE
}

/// Run `work` on a single-flight worker thread bounded by `deadline`.
///
/// A caller arriving while an earlier crop worker is still running waits for
/// its turn until `deadline`, even when that worker's own caller already gave
/// up: under load the blocked WindowServer call usually returns soon. Waiting
/// out the deadline gives [`SkipReason::TimedOut`]. Only a worker stalled for
/// longer than `stall_patience` ([`WEDGED_WORKER_AFTER`] in production) is
/// treated as wedged and refused at once
/// with [`SkipReason::WorkerStalled`], which hands off to native capture.
///
/// The underlying window-list, display, parent, and panel lookups run inline
/// on their single-flight leader when no matching flight is active, so running
/// `try_crop_window` behind `gate` guarantees a stalled WindowServer leader
/// cannot block the caller past `deadline` and caps stranded workers to
/// one at a time.
fn run_bounded_crop<T, F>(
    gate: &Arc<SingleFlight>,
    deadline: Instant,
    stall_patience: Duration,
    work: F,
) -> Result<T, SkipReason>
where
    T: Send + 'static,
    F: FnOnce(&AtomicBool) -> Result<T, SkipReason> + Send + 'static,
{
    if Instant::now() >= deadline {
        return Err(SkipReason::TimedOut);
    }
    match gate.run_next_within_stall_patience(
        "cua-shared-display",
        deadline,
        stall_patience,
        move |gave_up| {
            if gave_up.load(Ordering::Acquire) {
                return Err(SkipReason::TimedOut);
            }
            objc2::rc::autoreleasepool(|_| work(&gave_up))
        },
    ) {
        Ok(result) => result,
        Err(Unanswered::Refused(Turned::Busy {
            stalled: Some(since),
            ..
        })) if since.elapsed() >= stall_patience && Instant::now() < deadline => {
            Err(SkipReason::WorkerStalled)
        }
        Err(Unanswered::TimedOut | Unanswered::Refused(_)) => Err(SkipReason::TimedOut),
        Err(Unanswered::NotStarted(_) | Unanswered::Lost) => Err(SkipReason::WorkerFailed),
    }
}

/// Validate `deadline` and candidate eligibility, then run the crop on the
/// bounded single-flight worker against the whole capture `deadline`.
///
/// A staged frame already holds the pixels, so the crop itself costs a few
/// milliseconds; what it waits on is WindowServer metadata. Cutting it off
/// early only to start cold ScreenCaptureKit and SkyLight captures against the
/// same saturated WindowServer made both fail, so there is no separate
/// sub-budget: the worker may use the whole deadline, and a timeout here ends
/// the capture instead of handing off (see `capture::route_after_shared_display`).
/// Clean refusals (covered, off screen, stale, panel, or a panel check
/// hitting [`PANEL_CHECK_MAX_WAIT`] while budget remains) still return as soon
/// as they are known and hand the remaining budget to native capture.
fn run_try_crop_window<T, F>(
    gate: &Arc<SingleFlight>,
    seen: &WindowDescription,
    off_space: bool,
    deadline: Instant,
    run: F,
) -> (Result<T, SkipReason>, StepTimings)
where
    T: Send + 'static,
    F: FnOnce(WindowDescription, Instant, &AtomicBool, &StepTracker) -> Result<T, SkipReason>
        + Send
        + 'static,
{
    if let Err(reason) = check_deadline(Instant::now(), deadline) {
        return (Err(reason), StepTimings::default());
    }
    if let Err(reason) = check_crop_candidate(seen, off_space) {
        return (Err(reason), StepTimings::default());
    }
    let seen = seen.clone();
    let tracker = Arc::new(StepTracker::new());
    let worker_tracker = Arc::clone(&tracker);
    let result = run_bounded_crop(gate, deadline, WEDGED_WORKER_AFTER, move |gave_up| {
        run(seen, deadline, gave_up, &worker_tracker)
    });
    (result, tracker.snapshot(Instant::now()))
}

/// Attempt to satisfy a window capture by cropping `seen` out of a verified
/// pre-captured main-display PNG at `path` under `root`, bounded by
/// `deadline`.
///
/// `info` is the caller's validated `display_frame_info`, if any. When it
/// converts (see [`caller_metadata`]) the display and on-screen window lookups
/// answer from it instead of WindowServer, and the staged PNG must have
/// exactly the pixel size it declares.
///
/// Returns `Err((SkipReason, StepTimings))` whenever the deadline expires, a
/// prior worker is stalled, the window is not strictly eligible, or the file
/// cannot be verified. Callers fall back to native capture on every refusal
/// except [`SkipReason::TimedOut`].
pub(super) fn try_crop_window(
    seen: &WindowDescription,
    seen_at: Instant,
    off_space: bool,
    root: &Path,
    path: &Path,
    info: Option<&DisplayFrameInfo>,
    deadline: Instant,
) -> Result<(RawCapture, WindowDescription, StepTimings), (SkipReason, StepTimings)> {
    let root = root.to_path_buf();
    let path = path.to_path_buf();
    let info = info.cloned();
    let (result, timings) = run_try_crop_window(
        shared_display_gate(),
        seen,
        off_space,
        deadline,
        move |seen, deadline, gave_up, tracker| {
            let effective_now = || {
                if gave_up.load(Ordering::Acquire) {
                    deadline
                } else {
                    Instant::now()
                }
            };
            // At most one full (off-screen included) window list per crop,
            // read only if the sharing-indicator fallback needs it. The
            // Open/Save panel check never reads it: it lists only the panel
            // service's own windows.
            let full_list = OnceCell::new();
            let all_windows = || full_list.get_or_init(all_descriptions).as_slice();
            let metadata = info.as_ref().and_then(|info| caller_metadata(info, &seen));
            let expected_pixels = metadata.as_ref().map(|metadata| metadata.pixels);
            let sources = crop_sources(
                metadata,
                |d| displays::active_within(Some(d)),
                |d| on_screen_descriptions_since_within(Instant::now(), Some(d)),
            );
            let names_listed = sources.names_listed;
            try_crop_window_with_panel_meta(
                &seen,
                off_space,
                deadline,
                effective_now,
                tracker,
                sources.verify_before_crop,
                sources.displays,
                |window, d| parent::query_window_parent_cached_within(window, Some(d)),
                || {
                    read_verified_png(&root, &path, REQUIRED_OWNER_UID).filter(|png| {
                        expected_pixels.is_none_or(|pixels| png_dimensions(png) == Some(pixels))
                    })
                },
                sources.on_screen,
                |target, display_frame, front_to_back, d| {
                    check_unoccluded(
                        target,
                        display_frame,
                        front_to_back,
                        names_listed,
                        d,
                        all_windows,
                    )
                },
                |window, d| {
                    let outcome = is_open_save_panel_for_request_within(window, seen_at, Some(d));
                    let is_panel = match outcome.is_panel {
                        Bounded::Ready(Ok(is_panel)) => Bounded::Ready(is_panel),
                        Bounded::Ready(Err(GaveUp)) | Bounded::TimedOut => Bounded::TimedOut,
                    };
                    (is_panel, Some(outcome.meta))
                },
            )
        },
    );
    match result {
        Ok((raw, verified)) => Ok((raw, verified, timings)),
        Err(reason) => Err((reason, timings)),
    }
}

/// The caller's `display_frame_info`, converted for one crop of `seen`.
#[derive(Clone, Debug, PartialEq)]
struct CallerMetadata {
    /// The main display the staged frame shows.
    display: displays::Display,
    /// The staged frame's declared size in pixels.
    pixels: (u32, u32),
    /// The on-screen windows at capture time, front to back, when the list
    /// reaches `seen`; `None` sends the occlusion snapshot to WindowServer.
    windows: Option<Arc<[WindowDescription]>>,
}

/// Convert validated `info` for a crop of `seen`, or `None` to ignore it.
///
/// - The staged frame is always of the main display, whose CoreGraphics
///   origin is `(0, 0)`. Metadata for any other origin is ignored.
/// - The window list is used only when it contains `seen`. The list runs
///   front to back, so every window that could cover `seen` comes before it,
///   even when the caller truncated the back of the list. A list without
///   `seen` (complete or truncated) cannot prove anything about it, so the
///   snapshot then comes from WindowServer.
/// - Listed windows carry no owner or title names. The target keeps the names
///   from `seen`; other windows get none, so name-based matches (the Dock
///   backing window) fall back to layer, frame and executable checks.
/// - A window without `alpha` counts as opaque, which fails closed when it
///   intersects the target. The target without `alpha` keeps `seen.alpha`.
fn caller_metadata(info: &DisplayFrameInfo, seen: &WindowDescription) -> Option<CallerMetadata> {
    let source = &info.display;
    if source.x != 0.0 || source.y != 0.0 {
        return None;
    }
    let display = displays::Display {
        id: source.id,
        main: true,
        frame: WindowBounds {
            x: 0.0,
            y: 0.0,
            width: source.width,
            height: source.height,
        },
        scale: Some(source.scale),
        mirrored: false,
    };
    let windows = info
        .windows
        .as_deref()
        .filter(|windows| windows.iter().any(|w| w.window_id == seen.window_id))
        .map(|windows| {
            windows
                .iter()
                .map(|w| {
                    let target = w.window_id == seen.window_id;
                    WindowDescription {
                        window_id: w.window_id,
                        pid: w.pid,
                        app_name: if target {
                            seen.app_name.clone()
                        } else {
                            String::new()
                        },
                        title: if target {
                            seen.title.clone()
                        } else {
                            String::new()
                        },
                        bounds: WindowBounds {
                            x: w.x,
                            y: w.y,
                            width: w.width,
                            height: w.height,
                        },
                        layer: w.layer,
                        is_on_screen: true,
                        alpha: w.alpha.unwrap_or(if target { seen.alpha } else { 1.0 }),
                    }
                })
                .collect()
        });
    Some(CallerMetadata {
        display,
        pixels: (source.pixel_width, source.pixel_height),
        windows,
    })
}

/// The display and on-screen window lookups for one crop: answered from
/// [`CallerMetadata`] where it has the answer, from WindowServer otherwise.
struct CropSources<D, W> {
    displays: D,
    on_screen: W,
    /// Whether on-screen windows carry WindowServer's owner and title names.
    names_listed: bool,
    /// Whether `on_screen` comes from the caller's capture-time window list
    /// rather than a live WindowServer scan.
    verify_before_crop: bool,
}

#[allow(clippy::type_complexity)]
fn crop_sources(
    metadata: Option<CallerMetadata>,
    live_displays: impl FnOnce(Instant) -> Bounded<Vec<displays::Display>>,
    live_on_screen: impl FnOnce(Instant) -> Bounded<Arc<[WindowDescription]>>,
) -> CropSources<
    impl FnOnce(Instant) -> Bounded<Vec<displays::Display>>,
    impl FnOnce(Instant) -> Bounded<Arc<[WindowDescription]>>,
> {
    let (display, windows) = match metadata {
        Some(metadata) => (Some(metadata.display), metadata.windows),
        None => (None, None),
    };
    CropSources {
        names_listed: windows.is_none(),
        verify_before_crop: windows.is_some(),
        displays: move |deadline| match display {
            Some(display) => Bounded::Ready(vec![display]),
            None => live_displays(deadline),
        },
        on_screen: move |deadline| match windows {
            Some(windows) => Bounded::Ready(windows),
            None => live_on_screen(deadline),
        },
    }
}

/// Width and height from a PNG's `IHDR` chunk, without decoding the image.
pub(super) fn png_dimensions(png: &[u8]) -> Option<(u32, u32)> {
    const SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
    if png.get(..8)? != SIGNATURE || png.get(12..16)? != b"IHDR" {
        return None;
    }
    let read = |at: usize| Some(u32::from_be_bytes(png.get(at..at + 4)?.try_into().ok()?));
    Some((read(16)?, read(20)?))
}

/// The crop pipeline, ordered so WindowServer is asked as little as possible:
///
/// 1. `displays` and `parent` come from observer-backed caches (warmed at
///    daemon start and after each capture), so they cost an IPC only when
///    cold or invalidated.
/// 2. `read_crop` decodes and crops the staged PNG (no IPC).
/// 3. `winlist` reads ONE on-screen, front-to-back window list, from a scan
///    that started after the crop (an in-flight scan that started earlier is
///    not reused). It serves both as the occlusion snapshot and as the
///    post-crop confirmation that the window still matches `seen`. Together
///    with `seen` (read before the attempt) it brackets the crop, which is
///    what the separate `describe_window` round trip used to provide.
/// 4. `verify`, `dock` and `panel` answer from that snapshot in memory. Only
///    a confirmed Dock backing window, a sharing-indicator candidate, or a
///    live Open/Save panel service needs anything more. The first two are
///    cached or read the full window list; the panel check lists only the
///    windows of the running panel service processes.
///
/// When `verify_before_crop` is `true` (the caller supplied the on-screen
/// window list captured with the frame, so it does not need to bracket a live
/// read), `winlist`, `verify`, and occlusion run before `parent` and
/// `read_crop` so occluded or stale targets are refused without querying
/// window parents or decoding the PNG.
///
/// Every check still fails closed: a missing, moved, covered, off-screen,
/// parented or panel window is refused, and a timed-out lookup is refused.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn try_crop_window_with<FDisplays, FParent, FRead, FOnScreen, FCheck, FPanel>(
    seen: &WindowDescription,
    off_space: bool,
    deadline: Instant,
    now: impl Fn() -> Instant,
    tracker: &StepTracker,
    verify_before_crop: bool,
    active_displays: FDisplays,
    window_parent: FParent,
    read_png: FRead,
    on_screen: FOnScreen,
    check_occlusion: FCheck,
    is_panel: FPanel,
) -> Result<(RawCapture, WindowDescription), SkipReason>
where
    FDisplays: FnOnce(Instant) -> Bounded<Vec<displays::Display>>,
    FParent: FnOnce(&WindowDescription, Instant) -> Bounded<Option<Option<u32>>>,
    FRead: FnOnce() -> Option<Vec<u8>>,
    FOnScreen: FnOnce(Instant) -> Bounded<Arc<[WindowDescription]>>,
    FCheck: FnOnce(
        &WindowDescription,
        &WindowBounds,
        &[WindowDescription],
        Instant,
    ) -> Result<(), SkipReason>,
    FPanel: FnOnce(&WindowDescription, Instant) -> Bounded<bool>,
{
    try_crop_window_with_panel_meta(
        seen,
        off_space,
        deadline,
        now,
        tracker,
        verify_before_crop,
        active_displays,
        window_parent,
        read_png,
        on_screen,
        check_occlusion,
        |window, d| (is_panel(window, d), None),
    )
}

#[allow(clippy::too_many_arguments)]
fn try_crop_window_with_panel_meta<FDisplays, FParent, FRead, FOnScreen, FCheck, FPanel>(
    seen: &WindowDescription,
    off_space: bool,
    deadline: Instant,
    now: impl Fn() -> Instant,
    tracker: &StepTracker,
    verify_before_crop: bool,
    active_displays: FDisplays,
    window_parent: FParent,
    read_png: FRead,
    on_screen: FOnScreen,
    check_occlusion: FCheck,
    is_panel: FPanel,
) -> Result<(RawCapture, WindowDescription), SkipReason>
where
    FDisplays: FnOnce(Instant) -> Bounded<Vec<displays::Display>>,
    FParent: FnOnce(&WindowDescription, Instant) -> Bounded<Option<Option<u32>>>,
    FRead: FnOnce() -> Option<Vec<u8>>,
    FOnScreen: FnOnce(Instant) -> Bounded<Arc<[WindowDescription]>>,
    FCheck: FnOnce(
        &WindowDescription,
        &WindowBounds,
        &[WindowDescription],
        Instant,
    ) -> Result<(), SkipReason>,
    FPanel: FnOnce(&WindowDescription, Instant) -> (Bounded<bool>, Option<PanelCheckMeta>),
{
    check_deadline(now(), deadline)?;
    check_crop_candidate(seen, off_space)?;
    let Bounded::Ready(displays) = time_step(tracker, CropStep::Displays, &now, || {
        active_displays(deadline)
    }) else {
        return Err(SkipReason::TimedOut);
    };
    let (display, local) =
        displays::holding(seen, &displays).ok_or(SkipReason::NotContainedInDisplay)?;
    if !display.main {
        return Err(SkipReason::NotMainDisplay);
    }
    let verify_and_check_occlusion = || -> Result<WindowDescription, SkipReason> {
        check_deadline(now(), deadline)?;
        let Bounded::Ready(front_to_back) =
            time_step(tracker, CropStep::Winlist, &now, || on_screen(deadline))
        else {
            return Err(SkipReason::TimedOut);
        };
        check_deadline(now(), deadline)?;
        let current = time_step(tracker, CropStep::Verify, &now, || {
            let current = verify_unchanged(
                seen,
                front_to_back
                    .iter()
                    .find(|w| w.window_id == seen.window_id)
                    .cloned(),
            )?;
            // The snapshot is newer than `seen`: re-apply the candidate rules to
            // it (a window that became transparent is refused too).
            check_crop_candidate(&current, false)?;
            Ok(current)
        })?;
        time_step(tracker, CropStep::Dock, &now, || {
            check_occlusion(seen, &display.frame, &front_to_back, deadline)
        })?;
        Ok(current)
    };
    let read_and_crop = || -> Result<RawCapture, SkipReason> {
        check_deadline(now(), deadline)?;
        let Bounded::Ready(parent_id) = time_step(tracker, CropStep::Parent, &now, || {
            window_parent(seen, deadline)
        }) else {
            return Err(SkipReason::TimedOut);
        };
        if parent_id != Some(None) {
            return Err(SkipReason::HasParent);
        }
        check_deadline(now(), deadline)?;
        let png = time_step(tracker, CropStep::ReadCrop, &now, read_png)
            .ok_or(SkipReason::InvalidFrame)?;
        check_deadline(now(), deadline)?;
        time_step(tracker, CropStep::ReadCrop, &now, || {
            crop_window_from_png(&png, &display.frame, display.scale, &local)
        })
    };
    let (raw, current) = if verify_before_crop {
        let current = verify_and_check_occlusion()?;
        let raw = read_and_crop()?;
        (raw, current)
    } else {
        let raw = read_and_crop()?;
        let current = verify_and_check_occlusion()?;
        (raw, current)
    };
    let panel_started = now();
    check_deadline(panel_started, deadline)?;
    let panel_deadline = panel_started
        .checked_add(PANEL_CHECK_MAX_WAIT)
        .map_or(deadline, |cap| cap.min(deadline));
    let (panel_result, panel_meta) = time_step(tracker, CropStep::Panel, &now, || {
        is_panel(seen, panel_deadline)
    });
    if let Some(meta) = panel_meta {
        tracker.set_panel_meta(meta);
    }
    let Bounded::Ready(is_panel) = panel_result else {
        return Err(if panel_deadline < deadline && now() < deadline {
            SkipReason::PanelCheckTimedOut
        } else {
            SkipReason::TimedOut
        });
    };
    if is_panel {
        return Err(SkipReason::OpenSavePanel);
    }
    check_deadline(now(), deadline)?;
    Ok((raw, current))
}

fn check_crop_candidate(seen: &WindowDescription, off_space: bool) -> Result<(), SkipReason> {
    if off_space {
        Err(SkipReason::OffSpace)
    } else if seen.layer != 0 {
        Err(SkipReason::NonNormalLayer)
    } else if !seen.is_on_screen {
        Err(SkipReason::OffScreen)
    } else if !seen.alpha.is_finite() || seen.alpha <= 0.0 {
        Err(SkipReason::Transparent)
    } else {
        Ok(())
    }
}

fn verify_unchanged(
    seen: &WindowDescription,
    now: Option<WindowDescription>,
) -> Result<WindowDescription, SkipReason> {
    match now {
        Some(now) if sck::same(seen, &now) => Ok(now),
        _ => Err(SkipReason::Stale),
    }
}

fn rect_edges(rect: &WindowBounds) -> Option<[f64; 4]> {
    let edges = [rect.x, rect.y, rect.x + rect.width, rect.y + rect.height];
    let [left, top, right, bottom] = edges;
    (edges.iter().all(|v| v.is_finite()) && left < right && top < bottom).then_some(edges)
}

fn rects_intersect(a: &WindowBounds, b: &WindowBounds) -> bool {
    let (Some(a), Some(b)) = (rect_edges(a), rect_edges(b)) else {
        return false;
    };
    a[0] < b[2] && a[2] > b[0] && a[1] < b[3] && a[3] > b[1]
}

fn rect_contains(outer: &WindowBounds, inner: &WindowBounds) -> bool {
    let (Some(o), Some(i)) = (rect_edges(outer), rect_edges(inner)) else {
        return false;
    };
    i[0] >= o[0] && i[1] >= o[1] && i[2] <= o[2] && i[3] <= o[3]
}

fn rects_match(a: &WindowBounds, b: &WindowBounds) -> bool {
    rect_edges(a).is_some()
        && rect_edges(b).is_some()
        && (a.x - b.x).abs() <= FRAME_MATCH_EPSILON
        && (a.y - b.y).abs() <= FRAME_MATCH_EPSILON
        && (a.width - b.width).abs() <= FRAME_MATCH_EPSILON
        && (a.height - b.height).abs() <= FRAME_MATCH_EPSILON
}

/// True when `window` matches macOS's single full-display `Dock` backing window
/// at `kCGDockWindowLevel` (layer 20). macOS paints the Dock bar itself inside
/// this transparent full-display surface and exposes no separate window for the
/// bar, so callers must also confirm the PID matches [`DOCK_EXECUTABLE_PATH`]
/// and `target` remains wholly inside the display's usable `visibleFrame`.
///
/// `names_listed` is false for a caller-supplied window list, which carries no
/// owner or title names; the layer, frame and the executable check still
/// apply.
fn is_dock_backing_window(
    window: &WindowDescription,
    display_frame: &WindowBounds,
    names_listed: bool,
) -> bool {
    window.layer == DOCK_WINDOW_LAYER
        && (!names_listed
            || (window.app_name == DOCK_WINDOW_NAME && window.title == DOCK_WINDOW_NAME))
        && rects_match(&window.bounds, display_frame)
}

fn is_dock_executable_path(path: &str) -> bool {
    path == DOCK_EXECUTABLE_PATH
}

fn is_dock_process(pid: i32) -> bool {
    pid > 0
        && executable_for_pid(pid)
            .as_deref()
            .is_some_and(is_dock_executable_path)
}

/// True when `window` matches the owner, layer, shape, and containment of a
/// macOS window-sharing indicator pill attached inside `target`. Callers must
/// still confirm `target` is its parent window and that WindowServer pairs it
/// with AppKit's theme-widget service before skipping it.
fn is_sharing_indicator_candidate(window: &WindowDescription, target: &WindowDescription) -> bool {
    window.pid == target.pid
        && window.layer == 0
        && is_description_indicator_shaped(window)
        && rect_contains(&target.bounds, &window.bounds)
}

/// Convert the primary `NSScreen`'s AppKit `visibleFrame` (bottom-left origin,
/// y up) into CoreGraphics top-left coordinates when `screen.frame` matches
/// `display_frame`.
fn visible_frame_in_cg_coords(
    screen: Screen,
    display_frame: &WindowBounds,
) -> Option<WindowBounds> {
    let frame = WindowBounds {
        x: screen.frame.x,
        y: screen.frame.y,
        width: screen.frame.width,
        height: screen.frame.height,
    };
    if !rects_match(&frame, display_frame) {
        return None;
    }
    let visible = WindowBounds {
        x: display_frame.x + (screen.visible.x - screen.frame.x),
        y: display_frame.y
            + (screen.frame.height - (screen.visible.y - screen.frame.y) - screen.visible.height),
        width: screen.visible.width,
        height: screen.visible.height,
    };
    rect_contains(display_frame, &visible).then_some(visible)
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct CachedVisibleFrame {
    fetched_at: Instant,
    screen: Screen,
    dock_pid: Option<i32>,
    observer_backed: bool,
}

struct VisibleFrameCache {
    /// Incremented on every invalidation so a concurrent fetch that started
    /// before a display, screen-parameter, Space, workspace, or lock change
    /// cannot write a stale snapshot back.
    generation: u64,
    entry: Option<CachedVisibleFrame>,
}

impl VisibleFrameCache {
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

    fn store_if_current(&mut self, expected_generation: u64, entry: CachedVisibleFrame) {
        if self.generation != expected_generation {
            return;
        }
        if self
            .entry
            .is_some_and(|existing| existing.fetched_at > entry.fetched_at)
        {
            return;
        }
        self.entry = Some(entry);
    }

    fn is_fresh(&self, currently_observer_backed: bool, now: Instant) -> bool {
        let Some(entry) = self.entry else {
            return false;
        };
        let Some(age) = now.checked_duration_since(entry.fetched_at) else {
            return false;
        };
        age < visible_frame_entry_ttl(currently_observer_backed, entry.observer_backed)
            && (!currently_observer_backed || entry.observer_backed)
    }

    fn lookup_mut(
        &mut self,
        display_frame: &WindowBounds,
        dock_pid: Option<i32>,
        currently_observer_backed: bool,
        now: Instant,
    ) -> Option<WindowBounds> {
        let mut entry = self.entry?;
        if entry.dock_pid.zip(dock_pid).is_some_and(|(a, b)| a != b) {
            self.invalidate();
            return None;
        }
        let Some(age) = now.checked_duration_since(entry.fetched_at) else {
            self.invalidate();
            return None;
        };
        if age >= visible_frame_entry_ttl(currently_observer_backed, entry.observer_backed) {
            return None;
        }
        let Some(visible) = visible_frame_in_cg_coords(entry.screen, display_frame) else {
            self.invalidate();
            return None;
        };
        if entry.dock_pid.is_none() && dock_pid.is_some() {
            entry.dock_pid = dock_pid;
            self.entry = Some(entry);
        }
        Some(visible)
    }
}

fn visible_frame_cache() -> &'static Mutex<VisibleFrameCache> {
    static CACHE: Mutex<VisibleFrameCache> = Mutex::new(VisibleFrameCache::new());
    &CACHE
}

fn lock_visible_frame_cache(cache: &Mutex<VisibleFrameCache>) -> MutexGuard<'_, VisibleFrameCache> {
    cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

type VisibleFrameFlights = KeyedSingleFlight<(), (u64, Option<i32>), Option<Screen>>;

fn visible_frame_flights() -> &'static VisibleFrameFlights {
    static FLIGHTS: OnceLock<VisibleFrameFlights> = OnceLock::new();
    FLIGHTS.get_or_init(KeyedSingleFlight::new)
}

fn visible_frame_is_observer_backed(
    observers_registered: bool,
    appkit_event_loop_running: bool,
) -> bool {
    observers_registered && appkit_event_loop_running
}

fn visible_frame_entry_ttl(
    currently_observer_backed: bool,
    entry_observer_backed: bool,
) -> Duration {
    if currently_observer_backed && entry_observer_backed {
        jittered_observer_ttl(VISIBLE_FRAME_CACHE_OBSERVER_TTL)
    } else {
        VISIBLE_FRAME_CACHE_TTL
    }
}

/// Drop the cached primary-display `visibleFrame` snapshot and advance its
/// generation.
///
/// Safe to invoke from CoreGraphics's display-reconfiguration callback and
/// notification queues: acquires only a leaf mutex and makes no system calls.
pub(crate) fn invalidate_visible_frame_cache() {
    lock_visible_frame_cache(visible_frame_cache()).invalidate();
}

fn register_screen_parameters_observer() {
    static REGISTER: Once = Once::new();
    REGISTER.call_once(|| {
        use objc2_foundation::{NSNotification, NSNotificationCenter, NSString};
        use std::ptr::NonNull;

        // SAFETY: `NSNotificationCenter` is a Foundation class and safe to
        // register from any thread without initializing `NSApp`. Passing
        // `queue: None` runs `invalidate_visible_frame_cache` synchronously on
        // the posting thread (it acquires only a leaf mutex and makes no system
        // calls), eliminating the async queue stale-hit window.
        let center = unsafe { NSNotificationCenter::defaultCenter() };
        let name = NSString::from_str("NSApplicationDidChangeScreenParametersNotification");
        let block = block2::RcBlock::new(|_note: NonNull<NSNotification>| {
            invalidate_visible_frame_cache();
        });
        let token = unsafe {
            center.addObserverForName_object_queue_usingBlock(Some(&name), None, None, &block)
        };
        std::mem::forget(token);
        invalidate_visible_frame_cache();
    });
}

fn ensure_visible_frame_observers() -> bool {
    static INSTALLED: AtomicBool = AtomicBool::new(false);
    if INSTALLED.load(Ordering::Acquire) {
        return true;
    }
    let display_ok = crate::os::screen::watch_displays();
    let workspace_ok = crate::apps::ensure_frontmost_pid_observer();
    let space_ok = crate::input::skylight::ensure_active_space_observer();
    let lock_ok = crate::session::install_screen_lock_observer();
    if !(display_ok && workspace_ok && space_ok && lock_ok) {
        return false;
    }
    register_screen_parameters_observer();
    INSTALLED.store(true, Ordering::Release);
    true
}

fn read_primary_screen_inline() -> Option<Screen> {
    objc2::rc::autoreleasepool(|_| {
        crate::permissions::settings_window::screens()
            .into_iter()
            .next()
    })
}

/// Queue a non-blocking read of the primary `NSScreen` onto thread 0 so the
/// first staged display-frame crop hits a warm `visibleFrame` cache without
/// risking tripping `STALLED_IN_FLIGHT`.
///
/// Precondition when called off OS thread 0: the process's main thread must
/// actively drain (or be about to drain) `_dispatch_main_q` (e.g. via AppKit
/// `[NSApp run]` or [`crate::run_main_runloop`]). Otherwise the closure queued
/// via `dispatch_main_uncancellable` stays parked on `_dispatch_main_q` until
/// exit and never warms the cache.
pub(super) fn prewarm_visible_frame() {
    if !crate::session::has_graphic_access() {
        return;
    }
    prewarm_active_displays();
    crate::windows::prewarm_panel_service_cache();
    let warm = || {
        let observers_ok = ensure_visible_frame_observers();
        let observer_backed = visible_frame_is_observer_backed(
            observers_ok,
            crate::ax::main_thread::appkit_event_loop_running(),
        );
        let cache = visible_frame_cache();
        let (generation, started_at) = {
            let guard = lock_visible_frame_cache(cache);
            let now = Instant::now();
            if guard.is_fresh(observer_backed, now) {
                return;
            }
            (guard.generation, now)
        };
        if let Some(screen) = read_primary_screen_inline() {
            lock_visible_frame_cache(cache).store_if_current(
                generation,
                CachedVisibleFrame {
                    fetched_at: started_at,
                    screen,
                    dock_pid: None,
                    observer_backed,
                },
            );
        }
    };
    if objc2_foundation::MainThreadMarker::new().is_some() {
        warm();
    } else {
        crate::ax::main_thread::dispatch_main_uncancellable(warm);
    }
}

/// Fill the active-display cache on a background thread so the first staged
/// crop does not pay the cold display lookup (measured at over a second on a
/// busy WindowServer). The cache is invalidated by the display
/// reconfiguration callback, so a later resize is still picked up.
///
/// No once-flag is needed: the lookup is cached and coalesced, so a repeated
/// prewarm is a cache hit, and a failed thread spawn only means the first
/// crop warms the cache itself.
fn prewarm_active_displays() {
    let _ = std::thread::Builder::new()
        .name("cua-display-prewarm".into())
        .spawn(|| {
            let _ = displays::active();
        });
}

fn fetch_visible_frame_on_main(
    display_frame: WindowBounds,
    dock_pid: Option<i32>,
    observer_backed: bool,
    generation: u64,
    started_at: Instant,
    deadline: Instant,
) -> Option<Screen> {
    let read = move || {
        let screen = read_primary_screen_inline()?;
        // Populate the cache directly on thread 0 (guarded by generation and
        // frame match) so a read that finishes shortly after the caller gave up
        // still warms the next capture instead of paying another cold hop.
        if visible_frame_in_cg_coords(screen, &display_frame).is_some() {
            lock_visible_frame_cache(visible_frame_cache()).store_if_current(
                generation,
                CachedVisibleFrame {
                    fetched_at: started_at,
                    screen,
                    dock_pid,
                    observer_backed,
                },
            );
        }
        Some(screen)
    };
    if objc2_foundation::MainThreadMarker::new().is_some() {
        return read();
    }
    let remaining = deadline.checked_duration_since(Instant::now())?;
    let wait = remaining.min(VISIBLE_FRAME_MAX_WAIT);
    if wait.is_zero() {
        return None;
    }
    crate::ax::main_thread::run_on_main_queue(
        wait,
        crate::ax::main_thread::main_queue_pumped(),
        read,
    )
    .ok()
    .flatten()
}

#[allow(clippy::too_many_arguments)]
fn visible_frame_with_flight<N, G, F>(
    cache: &Mutex<VisibleFrameCache>,
    flights: &VisibleFrameFlights,
    display_frame: &WindowBounds,
    dock_pid: Option<i32>,
    observer_backed: bool,
    deadline: Instant,
    now: N,
    has_graphic_access: G,
    fetch: F,
) -> Bounded<Option<WindowBounds>>
where
    N: Fn() -> Instant,
    G: FnOnce() -> bool,
    F: FnOnce(u64, Instant, Instant) -> Option<Screen>,
{
    if Instant::now() >= deadline {
        return Bounded::TimedOut;
    }
    let hit = {
        let mut guard = lock_visible_frame_cache(cache);
        guard.lookup_mut(display_frame, dock_pid, observer_backed, now())
    };
    if let Some(visible) = hit {
        return Bounded::Ready(Some(visible));
    }
    if !has_graphic_access() {
        return Bounded::Ready(None);
    }
    let result = flights.run_until(
        (),
        Some(deadline),
        || (lock_visible_frame_cache(cache).generation, dock_pid),
        move || {
            let (generation, started_at) = {
                let mut guard = lock_visible_frame_cache(cache);
                let current = now();
                if guard
                    .lookup_mut(display_frame, dock_pid, observer_backed, current)
                    .is_some()
                {
                    return guard.entry.map(|entry| entry.screen);
                }
                (guard.generation, current)
            };
            let screen = fetch(generation, started_at, deadline)?;
            if visible_frame_in_cg_coords(screen, display_frame).is_some() {
                lock_visible_frame_cache(cache).store_if_current(
                    generation,
                    CachedVisibleFrame {
                        fetched_at: started_at,
                        screen,
                        dock_pid,
                        observer_backed,
                    },
                );
            }
            Some(screen)
        },
    );
    match result {
        Bounded::Ready(Some(screen)) => {
            Bounded::Ready(visible_frame_in_cg_coords(screen, display_frame))
        }
        Bounded::Ready(None) if Instant::now() >= deadline => Bounded::TimedOut,
        Bounded::Ready(None) => Bounded::Ready(None),
        Bounded::TimedOut => Bounded::TimedOut,
    }
}

fn main_display_visible_frame_within(
    display_frame: &WindowBounds,
    dock_pid: Option<i32>,
    deadline: Instant,
) -> Bounded<Option<WindowBounds>> {
    if Instant::now() >= deadline {
        return Bounded::TimedOut;
    }
    let observers_ok = ensure_visible_frame_observers();
    let observer_backed = visible_frame_is_observer_backed(
        observers_ok,
        crate::ax::main_thread::appkit_event_loop_running(),
    );
    let expected_frame = display_frame.clone();
    visible_frame_with_flight(
        visible_frame_cache(),
        visible_frame_flights(),
        display_frame,
        dock_pid,
        observer_backed,
        deadline,
        Instant::now,
        crate::session::has_graphic_access,
        move |generation, started_at, d| {
            fetch_visible_frame_on_main(
                expected_frame,
                dock_pid,
                observer_backed,
                generation,
                started_at,
                d,
            )
        },
    )
}

/// `Ok(())` when `target` appears on screen in `front_to_back` with matching
/// owner PID and no visible, non-desktop-layer window in front of it may
/// visually overlap its bounds.
///
/// Unlike click-routing hit-tests in `windows::covering`, visual occlusion must
/// keep failing closed on click-through overlays (such as translucent dimmers).
/// The only exceptions are:
/// - macOS's verified full-display `Dock` backing window, when `target` sits
///   wholly inside the display's `visibleFrame`; and
/// - a confirmed macOS window-sharing indicator (`window_sharing_indicator`)
///   pill owned by `target.pid` at layer 0, wholly contained in `target.bounds`,
///   and attached as a direct child of `target.window_id`.
///
/// `all_windows` supplies the full window list for the rare indicator
/// confirmation that the on-screen list cannot answer; the caller shares it
/// with the Open/Save panel check so one crop reads it at most once.
///
/// `names_listed` is false when `front_to_back` came from the caller's
/// `display_frame_info` (see [`is_dock_backing_window`]).
fn check_unoccluded<'a>(
    target: &WindowDescription,
    display_frame: &WindowBounds,
    front_to_back: &[WindowDescription],
    names_listed: bool,
    deadline: Instant,
    all_windows: impl FnOnce() -> &'a [WindowDescription],
) -> Result<(), SkipReason> {
    let mut all_windows = Some(all_windows);
    check_unoccluded_bounded(
        target,
        display_frame,
        front_to_back,
        names_listed,
        is_dock_process,
        |dock_pid| main_display_visible_frame_within(display_frame, Some(dock_pid), deadline),
        |window| parent::query_window_parent_cached_within(window, Some(deadline)),
        window_sharing_indicator_ids_in,
        || indicators_from_full_list(&mut all_windows, Instant::now(), deadline),
    )
}

/// Sharing-indicator ids from the full window list, read through
/// `all_windows` at most once. `check_unoccluded_bounded` caches the answer,
/// so a second call never happens; it would fail closed as a timeout.
fn indicators_from_full_list<'a>(
    all_windows: &mut Option<impl FnOnce() -> &'a [WindowDescription]>,
    now: Instant,
    deadline: Instant,
) -> Bounded<HashSet<u32>> {
    match all_windows.take() {
        Some(read) if now < deadline => Bounded::Ready(window_sharing_indicator_ids_in(read())),
        _ => Bounded::TimedOut,
    }
}

#[allow(clippy::too_many_arguments)]
fn check_unoccluded_bounded(
    target: &WindowDescription,
    display_frame: &WindowBounds,
    front_to_back: &[WindowDescription],
    names_listed: bool,
    mut is_dock_pid: impl FnMut(i32) -> bool,
    mut visible_frame: impl FnMut(i32) -> Bounded<Option<WindowBounds>>,
    mut window_parent: impl FnMut(&WindowDescription) -> Bounded<Option<Option<u32>>>,
    mut indicators_in: impl FnMut(&[WindowDescription]) -> HashSet<u32>,
    mut all_indicators: impl FnMut() -> Bounded<HashSet<u32>>,
) -> Result<(), SkipReason> {
    // Pass 1 (pure in-memory, zero syscalls/IPCs): reject immediately on a
    // missing/stale target or any intersecting visible window that cannot
    // qualify as a Dock backing window or same-PID sharing-indicator pill.
    // Because the Dock backing window sits at layer 20 ahead of layer-0 app
    // windows in `front_to_back`, deferring it here avoids `proc_pidpath` and
    // AppKit `visibleFrame` waits whenever a normal layer-0 window already
    // occludes `target`.
    let mut target_present = false;
    let mut deferred = Vec::new();
    for window in front_to_back {
        if window.window_id == target.window_id {
            if window.pid == target.pid && window.is_on_screen {
                target_present = true;
                break;
            }
            return Err(SkipReason::Stale);
        }
        if !is_visible_window(window)
            || window.layer < 0
            || !rects_intersect(&window.bounds, &target.bounds)
        {
            continue;
        }
        if is_dock_backing_window(window, display_frame, names_listed)
            || is_sharing_indicator_candidate(window, target)
        {
            deferred.push(window);
            continue;
        }
        return Err(SkipReason::Occluded(OcclusionReason::Window {
            layer: window.layer,
        }));
    }
    if !target_present {
        return Err(SkipReason::Stale);
    }

    // Pass 2: verify every deferred candidate in original front-to-back order.
    let mut cached_visible: Option<Option<WindowBounds>> = None;
    let mut cached_indicators_in: Option<HashSet<u32>> = None;
    let mut cached_all_indicators: Option<HashSet<u32>> = None;
    for window in deferred {
        if is_dock_backing_window(window, display_frame, names_listed) && is_dock_pid(window.pid) {
            let usable = match cached_visible.as_ref() {
                Some(usable) => usable,
                None => match visible_frame(window.pid) {
                    Bounded::Ready(usable) => cached_visible.insert(usable),
                    Bounded::TimedOut => return Err(SkipReason::TimedOut),
                },
            };
            match usable.as_ref() {
                Some(usable) if rect_contains(usable, &target.bounds) => continue,
                Some(_) => return Err(SkipReason::Occluded(OcclusionReason::DockStrip)),
                None => {
                    return Err(SkipReason::Occluded(
                        OcclusionReason::DockVisibleFrameUnavailable,
                    ));
                }
            }
        }
        if is_sharing_indicator_candidate(window, target) {
            let Bounded::Ready(parent_id) = window_parent(window) else {
                return Err(SkipReason::TimedOut);
            };
            if parent_id == Some(Some(target.window_id)) {
                // Check the already-read on-screen list first; only fall back to
                // the full window list when still unconfirmed, because AppKit's
                // theme-widget service window can be reported off screen.
                let in_list =
                    cached_indicators_in.get_or_insert_with(|| indicators_in(front_to_back));
                let confirmed = if in_list.contains(&window.window_id) {
                    true
                } else {
                    let all = match cached_all_indicators.as_ref() {
                        Some(all) => all,
                        None => match all_indicators() {
                            Bounded::Ready(all) => cached_all_indicators.insert(all),
                            Bounded::TimedOut => return Err(SkipReason::TimedOut),
                        },
                    };
                    all.contains(&window.window_id)
                };
                if confirmed {
                    continue;
                }
            }
        }
        return Err(SkipReason::Occluded(OcclusionReason::Window {
            layer: window.layer,
        }));
    }
    Ok(())
}

/// Open and read `path` strictly below `root` without following any symlink at
/// any component beneath `root`. Requires at least one intermediate directory
/// and verifies every traversed subdirectory plus the final regular file are
/// owned by `required_owner` and not writable by group or other.
pub(super) fn read_verified_png(root: &Path, path: &Path, required_owner: u32) -> Option<Vec<u8>> {
    if !root.is_absolute() || !path.is_absolute() {
        return None;
    }
    let rel = path.strip_prefix(root).ok()?;
    let mut components = Vec::new();
    for component in rel.components() {
        match component {
            Component::Normal(segment) if !segment.is_empty() => {
                let cstr = CString::new(segment.as_bytes()).ok()?;
                components.push(cstr);
            }
            _ => return None,
        }
    }
    // Require at least one subdirectory under `root` so the caller-managed
    // directory itself is checked for `required_owner` and non-writable mode.
    if components.len() < 2 {
        return None;
    }

    let root_cstr = CString::new(root.as_os_str().as_bytes()).ok()?;
    let root_fd = unsafe {
        libc::open(
            root_cstr.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if root_fd < 0 {
        return None;
    }
    let mut dir = unsafe { OwnedFd::from_raw_fd(root_fd) };

    let (dirs, file) = components.split_at(components.len() - 1);
    for segment in dirs {
        let next_fd = unsafe {
            libc::openat(
                dir.as_raw_fd(),
                segment.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if next_fd < 0 {
            return None;
        }
        let next = unsafe { OwnedFd::from_raw_fd(next_fd) };
        let st = fstat_fd(next.as_raw_fd())?;
        if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR
            || st.st_uid != required_owner
            || (st.st_mode & 0o022) != 0
        {
            return None;
        }
        dir = next;
    }

    let file_fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            file[0].as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if file_fd < 0 {
        return None;
    }
    let file_handle = unsafe { OwnedFd::from_raw_fd(file_fd) };
    let st = fstat_fd(file_handle.as_raw_fd())?;
    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG
        || st.st_nlink != 1
        || st.st_uid != required_owner
        || (st.st_mode & 0o022) != 0
        || st.st_size <= 0
    {
        return None;
    }
    let size = usize::try_from(st.st_size).ok()?;
    if size > MAX_DISPLAY_FRAME_BYTES {
        return None;
    }

    let mut fs: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstatfs(file_handle.as_raw_fd(), &mut fs) } != 0
        || (fs.f_flags & (libc::MNT_LOCAL as u32)) == 0
    {
        return None;
    }

    let mut bytes = vec![0u8; size];
    let mut read_so_far = 0usize;
    while read_so_far < size {
        let n = unsafe {
            libc::read(
                file_handle.as_raw_fd(),
                bytes.as_mut_ptr().add(read_so_far).cast::<libc::c_void>(),
                size - read_so_far,
            )
        };
        if n < 0 {
            let err = std::io::Error::last_os_error().raw_os_error();
            if err == Some(libc::EINTR) {
                continue;
            }
            return None;
        }
        if n == 0 {
            return None;
        }
        read_so_far += n as usize;
    }
    Some(bytes)
}

fn fstat_fd(fd: libc::c_int) -> Option<libc::stat> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut st) } == 0 {
        Some(st)
    } else {
        None
    }
}

fn crop_window_from_png(
    png_bytes: &[u8],
    display_frame: &WindowBounds,
    display_scale: Option<f64>,
    local: &WindowBounds,
) -> Result<RawCapture, SkipReason> {
    let decoded = RgbaFrame::from_png(png_bytes).map_err(|_| SkipReason::InvalidFrame)?;
    let (img_w, img_h) = (decoded.width, decoded.height);
    let scale = backing_scale((display_frame.width, display_frame.height), (img_w, img_h))
        .map_err(|_| SkipReason::ScaleMismatch)?;
    if let Some(expected) = display_scale {
        if !expected.is_finite() || (scale - expected).abs() > 0.01 {
            return Err(SkipReason::ScaleMismatch);
        }
    }
    let px = round_u32(local.x * scale).ok_or(SkipReason::InvalidFrame)?;
    let py = round_u32(local.y * scale).ok_or(SkipReason::InvalidFrame)?;
    let pw = round_u32(local.width * scale).ok_or(SkipReason::InvalidFrame)?;
    let ph = round_u32(local.height * scale).ok_or(SkipReason::InvalidFrame)?;
    if pw == 0 || ph == 0 {
        return Err(SkipReason::InvalidFrame);
    }
    if px.checked_add(pw).is_none_or(|end| end > img_w)
        || py.checked_add(ph).is_none_or(|end| end > img_h)
    {
        return Err(SkipReason::InvalidFrame);
    }
    backing_scale((local.width, local.height), (pw, ph)).map_err(|_| SkipReason::ScaleMismatch)?;

    Ok(RawCapture {
        image: decoded
            .crop(px, py, pw, ph)
            .map_err(|_| SkipReason::InvalidFrame)?,
        native: (pw, ph),
    })
}

fn round_u32(value: f64) -> Option<u32> {
    if !value.is_finite() || value < 0.0 {
        return None;
    }
    let rounded = value.round();
    if rounded > f64::from(u32::MAX) {
        return None;
    }
    Some(rounded as u32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageBuffer, Rgba};
    use std::io::Cursor;
    use std::os::unix::fs::{symlink, PermissionsExt};

    #[allow(clippy::too_many_arguments)]
    fn check_unoccluded_with(
        target: &WindowDescription,
        display_frame: &WindowBounds,
        front_to_back: &[WindowDescription],
        is_dock_pid: impl FnMut(i32) -> bool,
        mut visible_frame: impl FnMut() -> Option<WindowBounds>,
        mut window_parent: impl FnMut(u32) -> Option<Option<u32>>,
        indicators_in: impl FnMut(&[WindowDescription]) -> HashSet<u32>,
        mut all_indicators: impl FnMut() -> HashSet<u32>,
    ) -> Result<(), SkipReason> {
        check_unoccluded_bounded(
            target,
            display_frame,
            front_to_back,
            true,
            is_dock_pid,
            |_| Bounded::Ready(visible_frame()),
            |window| Bounded::Ready(window_parent(window.window_id)),
            indicators_in,
            || Bounded::Ready(all_indicators()),
        )
    }

    fn win(
        id: u32,
        pid: i32,
        (x, y, width, height): (f64, f64, f64, f64),
        layer: i32,
        on_screen: bool,
        alpha: f64,
    ) -> WindowDescription {
        WindowDescription {
            window_id: id,
            pid,
            app_name: format!("App{id}"),
            title: format!("Win{id}"),
            bounds: WindowBounds {
                x,
                y,
                width,
                height,
            },
            layer,
            is_on_screen: on_screen,
            alpha,
        }
    }

    fn encode_rgba_png(width: u32, height: u32, pixel: impl Fn(u32, u32) -> [u8; 4]) -> Vec<u8> {
        let img = ImageBuffer::from_fn(width, height, |x, y| Rgba(pixel(x, y)));
        let mut out = Vec::new();
        img.write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
            .expect("encode test PNG");
        out
    }

    fn bounds(x: f64, y: f64, width: f64, height: f64) -> WindowBounds {
        WindowBounds {
            x,
            y,
            width,
            height,
        }
    }

    fn named_win(
        id: u32,
        pid: i32,
        app_name: &str,
        title: &str,
        rect: (f64, f64, f64, f64),
        layer: i32,
    ) -> WindowDescription {
        WindowDescription {
            app_name: app_name.to_owned(),
            title: title.to_owned(),
            ..win(id, pid, rect, layer, true, 1.0)
        }
    }

    #[test]
    fn crop_candidate_rejects_non_positive_and_nan_alpha() {
        let visible = win(1, 100, (0.0, 0.0, 200.0, 150.0), 0, true, 1.0);
        assert_eq!(check_crop_candidate(&visible, false), Ok(()));
        assert_eq!(
            check_crop_candidate(&visible, true),
            Err(SkipReason::OffSpace)
        );
        let floating = WindowDescription {
            layer: 3,
            ..visible.clone()
        };
        assert_eq!(
            check_crop_candidate(&floating, false),
            Err(SkipReason::NonNormalLayer)
        );
        let off_screen = WindowDescription {
            is_on_screen: false,
            ..visible
        };
        assert_eq!(
            check_crop_candidate(&off_screen, false),
            Err(SkipReason::OffScreen)
        );
        for alpha in [0.0, -0.0, -0.5, f64::NAN] {
            let candidate = win(1, 100, (0.0, 0.0, 200.0, 150.0), 0, true, alpha);
            assert_eq!(
                check_crop_candidate(&candidate, false),
                Err(SkipReason::Transparent),
                "alpha={alpha:?}"
            );
        }
    }

    #[test]
    fn occlusion_check_allows_fullscreen_dock_backing_within_visible_frame_only() {
        const DOCK_PID: i32 = 501;
        let display = bounds(0.0, 0.0, 1600.0, 1200.0);
        let usable = bounds(0.0, 30.0, 1600.0, 1080.0); // bottom y = 1110
        let dock = named_win(
            7,
            DOCK_PID,
            "Dock",
            "Dock",
            (0.0, 0.0, 1600.0, 1200.0),
            DOCK_WINDOW_LAYER,
        );
        let target = win(10, 100, (100.0, 100.0, 400.0, 300.0), 0, true, 1.0);
        let check =
            |target: &WindowDescription, list: &[WindowDescription], vf: Option<WindowBounds>| {
                check_unoccluded_with(
                    target,
                    &display,
                    list,
                    |pid| pid == DOCK_PID,
                    || vf.clone(),
                    |_| panic!("window_parent must not be read without an indicator candidate"),
                    |_| panic!("indicators_in must not be read without an indicator candidate"),
                    || panic!("all_indicators must not be read without an indicator candidate"),
                )
            };

        // Full-screen Dock backing window does not occlude a window inside visibleFrame.
        assert_eq!(
            check(
                &target,
                &[dock.clone(), target.clone()],
                Some(usable.clone())
            ),
            Ok(())
        );
        // Exact visibleFrame fit (maximized window) is also unoccluded.
        let maximized = win(10, 100, (0.0, 30.0, 1600.0, 1080.0), 0, true, 1.0);
        assert_eq!(
            check(
                &maximized,
                &[dock.clone(), maximized.clone()],
                Some(usable.clone())
            ),
            Ok(())
        );

        // Extending into the Dock's occupied strip (bottom, left, or right) fails closed.
        let over_bottom = win(10, 100, (400.0, 500.0, 800.0, 680.0), 0, true, 1.0);
        assert_eq!(
            check(
                &over_bottom,
                &[dock.clone(), over_bottom.clone()],
                Some(usable.clone())
            ),
            Err(SkipReason::Occluded(OcclusionReason::DockStrip))
        );
        let over_left = win(10, 100, (20.0, 100.0, 400.0, 300.0), 0, true, 1.0);
        assert_eq!(
            check(
                &over_left,
                &[dock.clone(), over_left.clone()],
                Some(bounds(80.0, 30.0, 1520.0, 1170.0))
            ),
            Err(SkipReason::Occluded(OcclusionReason::DockStrip))
        );
        let over_right = win(10, 100, (1200.0, 100.0, 350.0, 300.0), 0, true, 1.0);
        assert_eq!(
            check(
                &over_right,
                &[dock.clone(), over_right.clone()],
                Some(bounds(0.0, 30.0, 1520.0, 1170.0))
            ),
            Err(SkipReason::Occluded(OcclusionReason::DockStrip))
        );

        // Unavailable visibleFrame fails closed when the Dock backing window is present.
        assert_eq!(
            check(&target, &[dock.clone(), target.clone()], None),
            Err(SkipReason::Occluded(
                OcclusionReason::DockVisibleFrameUnavailable
            ))
        );

        // Spoofed owner PID, different title, smaller Dock surface, or wrong layer fail closed.
        let spoofed = named_win(
            8,
            999,
            "Dock",
            "Dock",
            (0.0, 0.0, 1600.0, 1200.0),
            DOCK_WINDOW_LAYER,
        );
        let mission_control = named_win(
            9,
            DOCK_PID,
            "Dock",
            "Mission Control",
            (0.0, 0.0, 1600.0, 1200.0),
            DOCK_WINDOW_LAYER,
        );
        let partial_dock = named_win(
            11,
            DOCK_PID,
            "Dock",
            "Dock",
            (50.0, 50.0, 500.0, 400.0),
            DOCK_WINDOW_LAYER,
        );
        let wrong_layer = named_win(12, DOCK_PID, "Dock", "Dock", (0.0, 0.0, 1600.0, 1200.0), 21);
        for (other, expected_layer) in [
            (spoofed, 20),
            (mission_control, 20),
            (partial_dock, 20),
            (wrong_layer, 21),
        ] {
            let mut vf_calls = 0usize;
            let res = check_unoccluded_with(
                &target,
                &display,
                &[other, target.clone()],
                |pid| pid == DOCK_PID,
                || {
                    vf_calls += 1;
                    Some(usable.clone())
                },
                |_| panic!("window_parent must not be read without an indicator candidate"),
                |_| panic!("indicators_in must not be read without an indicator candidate"),
                || panic!("all_indicators must not be read without an indicator candidate"),
            );
            assert_eq!(
                res,
                Err(SkipReason::Occluded(OcclusionReason::Window {
                    layer: expected_layer
                }))
            );
            assert_eq!(
                vf_calls, 0,
                "visibleFrame must not be read for non-Dock match"
            );
        }
    }

    #[test]
    fn occlusion_check_fails_closed_on_missing_or_covered_window() {
        let display = bounds(0.0, 0.0, 1600.0, 1200.0);
        let target = win(10, 100, (100.0, 100.0, 400.0, 300.0), 0, true, 1.0);
        let menubar = named_win(
            1,
            20,
            "Window Server",
            "Menubar",
            (0.0, 0.0, 1600.0, 25.0),
            24,
        );
        let hidden_overlay = win(2, 30, (100.0, 100.0, 400.0, 300.0), 0, true, 0.0);
        let wallpaper = win(3, 20, (0.0, 0.0, 1600.0, 1200.0), -20, true, 1.0);
        let off_screen = win(4, 30, (100.0, 100.0, 400.0, 300.0), 0, false, 1.0);
        let non_overlapping = named_win(
            5,
            40,
            "Calculator",
            "Calculator",
            (600.0, 100.0, 200.0, 200.0),
            0,
        );
        let overlapping_app = named_win(
            6,
            40,
            "Calculator",
            "Calculator",
            (450.0, 350.0, 200.0, 200.0),
            0,
        );
        let behind = win(7, 50, (120.0, 120.0, 200.0, 200.0), 0, true, 1.0);
        let check = |list: &[WindowDescription]| {
            check_unoccluded_with(
                &target,
                &display,
                list,
                |_| false,
                || panic!("visibleFrame must not be read without a Dock backing window"),
                |_| panic!("window_parent must not be read without an indicator candidate"),
                |_| panic!("indicators_in must not be read without an indicator candidate"),
                || panic!("all_indicators must not be read without an indicator candidate"),
            )
        };

        assert_eq!(
            check(&[
                menubar.clone(),
                hidden_overlay,
                wallpaper,
                off_screen,
                non_overlapping,
                target.clone(),
                behind,
            ]),
            Ok(())
        );
        assert_eq!(
            check(&[menubar.clone(), overlapping_app, target.clone()]),
            Err(SkipReason::Occluded(OcclusionReason::Window { layer: 0 }))
        );
        for layer in [3, 8, 24, 101] {
            let floating = named_win(8, 60, "Panel", "", (150.0, 150.0, 100.0, 100.0), layer);
            assert_eq!(
                check(&[floating, target.clone()]),
                Err(SkipReason::Occluded(OcclusionReason::Window { layer }))
            );
        }
        assert_eq!(check(&[]), Err(SkipReason::Stale));
        let wrong_pid = win(10, 999, (100.0, 100.0, 400.0, 300.0), 0, true, 1.0);
        assert_eq!(check(&[wrong_pid]), Err(SkipReason::Stale));
    }

    #[test]
    fn occlusion_check_skips_confirmed_sharing_indicator_child_pills_only() {
        const APP_PID: i32 = 100;
        const DOCK_PID: i32 = 501;
        let display = bounds(0.0, 0.0, 1600.0, 1200.0);
        let usable = bounds(0.0, 30.0, 1600.0, 1080.0);
        let target = win(10, APP_PID, (100.0, 100.0, 400.0, 300.0), 0, true, 1.0);
        let pill = named_win(
            11,
            APP_PID,
            "App10",
            "Window",
            (116.0, 116.0, 66.0, 20.0),
            0,
        );
        let edge_pill = named_win(
            12,
            APP_PID,
            "App10",
            "Window",
            (100.0, 100.0, 66.0, 20.0),
            0,
        );
        let dock = named_win(
            7,
            DOCK_PID,
            "Dock",
            "Dock",
            (0.0, 0.0, 1600.0, 1200.0),
            DOCK_WINDOW_LAYER,
        );

        // Confirmed directly from the on-screen list: skips the pill without reading all windows.
        let mut parent_calls = 0usize;
        let mut in_list_calls = 0usize;
        let mut all_calls = 0usize;
        assert_eq!(
            check_unoccluded_with(
                &target,
                &display,
                &[pill.clone(), target.clone()],
                |_| false,
                || panic!("visibleFrame must not be read without a Dock backing window"),
                |id| {
                    assert_eq!(id, 11);
                    parent_calls += 1;
                    Some(Some(10))
                },
                |list| {
                    assert_eq!(list.len(), 2);
                    in_list_calls += 1;
                    HashSet::from([11])
                },
                || {
                    all_calls += 1;
                    HashSet::new()
                },
            ),
            Ok(())
        );
        assert_eq!((parent_calls, in_list_calls, all_calls), (1, 1, 0));

        // Confirmed via the lazy full-list fallback (off-screen theme-widget service window),
        // cached across multiple confirmed pills and combined with the Dock backing window.
        let mut parent_calls = 0usize;
        let mut in_list_calls = 0usize;
        let mut all_calls = 0usize;
        assert_eq!(
            check_unoccluded_with(
                &target,
                &display,
                &[dock, pill.clone(), edge_pill, target.clone()],
                |pid| pid == DOCK_PID,
                || Some(usable.clone()),
                |_| {
                    parent_calls += 1;
                    Some(Some(10))
                },
                |_| {
                    in_list_calls += 1;
                    HashSet::new()
                },
                || {
                    all_calls += 1;
                    HashSet::from([11, 12])
                },
            ),
            Ok(())
        );
        assert_eq!((parent_calls, in_list_calls, all_calls), (2, 1, 1));

        // A real occluder behind a confirmed pill still fails closed.
        let occluder = named_win(13, 200, "Other", "Other", (200.0, 200.0, 120.0, 120.0), 0);
        assert_eq!(
            check_unoccluded_with(
                &target,
                &display,
                &[pill.clone(), occluder, target.clone()],
                |_| false,
                || panic!("visibleFrame must not be read"),
                |_| Some(Some(10)),
                |_| HashSet::from([11]),
                || panic!("all_indicators must not be read after in-list confirmation"),
            ),
            Err(SkipReason::Occluded(OcclusionReason::Window { layer: 0 }))
        );

        // Skipping a confirmed pill when target itself is absent still returns Stale.
        assert_eq!(
            check_unoccluded_with(
                &target,
                &display,
                &[pill],
                |_| false,
                || panic!("visibleFrame must not be read"),
                |_| Some(Some(10)),
                |_| HashSet::from([11]),
                || panic!("all_indicators must not be read after in-list confirmation"),
            ),
            Err(SkipReason::Stale)
        );
    }

    #[test]
    fn occlusion_check_fails_closed_for_unconfirmed_or_non_matching_same_pid_children() {
        const APP_PID: i32 = 100;
        let display = bounds(0.0, 0.0, 1600.0, 1200.0);
        let target = win(10, APP_PID, (100.0, 100.0, 400.0, 300.0), 0, true, 1.0);
        let pill = named_win(
            11,
            APP_PID,
            "App10",
            "Window",
            (116.0, 116.0, 66.0, 20.0),
            0,
        );

        // Indicator-shaped same-PID child that is NOT confirmed as a sharing indicator
        // (for example, a small inline rename field or popover) must fail closed.
        for returned_ids in [HashSet::new(), HashSet::from([999])] {
            let mut in_list_calls = 0usize;
            let mut all_calls = 0usize;
            assert_eq!(
                check_unoccluded_with(
                    &target,
                    &display,
                    &[pill.clone(), target.clone()],
                    |_| false,
                    || panic!("visibleFrame must not be read"),
                    |_| Some(Some(10)),
                    |_| {
                        in_list_calls += 1;
                        returned_ids.clone()
                    },
                    || {
                        all_calls += 1;
                        returned_ids.clone()
                    },
                ),
                Err(SkipReason::Occluded(OcclusionReason::Window { layer: 0 }))
            );
            assert_eq!((in_list_calls, all_calls), (1, 1));
        }

        // Non-indicator-shaped same-PID layer-0 children (popover, dropdown, inline rename,
        // or too-small surface), wrong PID, wrong layer, and pills extending outside target
        // all fail closed without querying parent or indicator lists.
        let rejected_before_parent = [
            (
                "too wide",
                win(20, APP_PID, (120.0, 120.0, 220.0, 20.0), 0, true, 1.0),
                0,
            ),
            (
                "too tall",
                win(21, APP_PID, (120.0, 120.0, 120.0, 80.0), 0, true, 1.0),
                0,
            ),
            (
                "too narrow",
                win(22, APP_PID, (120.0, 120.0, 24.0, 20.0), 0, true, 1.0),
                0,
            ),
            (
                "too short",
                win(23, APP_PID, (120.0, 120.0, 66.0, 10.0), 0, true, 1.0),
                0,
            ),
            (
                "other pid",
                win(24, APP_PID + 1, (116.0, 116.0, 66.0, 20.0), 0, true, 1.0),
                0,
            ),
            (
                "non-zero layer",
                win(25, APP_PID, (116.0, 116.0, 66.0, 20.0), 3, true, 1.0),
                3,
            ),
            (
                "extends left",
                win(26, APP_PID, (90.0, 116.0, 66.0, 20.0), 0, true, 1.0),
                0,
            ),
            (
                "extends top",
                win(27, APP_PID, (116.0, 95.0, 66.0, 20.0), 0, true, 1.0),
                0,
            ),
            (
                "extends right",
                win(28, APP_PID, (450.0, 116.0, 66.0, 20.0), 0, true, 1.0),
                0,
            ),
            (
                "extends bottom",
                win(29, APP_PID, (116.0, 390.0, 66.0, 20.0), 0, true, 1.0),
                0,
            ),
        ];
        for (label, candidate, expected_layer) in rejected_before_parent {
            let mut parent_calls = 0usize;
            let mut in_list_calls = 0usize;
            let mut all_calls = 0usize;
            let id = candidate.window_id;
            assert_eq!(
                check_unoccluded_with(
                    &target,
                    &display,
                    &[candidate, target.clone()],
                    |_| false,
                    || panic!("visibleFrame must not be read ({label})"),
                    |_| {
                        parent_calls += 1;
                        Some(Some(10))
                    },
                    |_| {
                        in_list_calls += 1;
                        HashSet::from([id])
                    },
                    || {
                        all_calls += 1;
                        HashSet::from([id])
                    },
                ),
                Err(SkipReason::Occluded(OcclusionReason::Window {
                    layer: expected_layer
                })),
                "{label}"
            );
            assert_eq!(
                (parent_calls, in_list_calls, all_calls),
                (0, 0, 0),
                "{label}: must not probe parent or indicators"
            );
        }

        // Indicator-shaped window whose parent is not `target` (unavailable, unparented,
        // or attached to a sibling window) must fail closed without lazy indicator lookups.
        for parent in [None, Some(None), Some(Some(99))] {
            let mut parent_calls = 0usize;
            let mut in_list_calls = 0usize;
            let mut all_calls = 0usize;
            assert_eq!(
                check_unoccluded_with(
                    &target,
                    &display,
                    &[pill.clone(), target.clone()],
                    |_| false,
                    || panic!("visibleFrame must not be read"),
                    |_| {
                        parent_calls += 1;
                        parent
                    },
                    |_| {
                        in_list_calls += 1;
                        HashSet::from([11])
                    },
                    || {
                        all_calls += 1;
                        HashSet::from([11])
                    },
                ),
                Err(SkipReason::Occluded(OcclusionReason::Window { layer: 0 })),
                "parent={parent:?}"
            );
            assert_eq!(
                (parent_calls, in_list_calls, all_calls),
                (1, 0, 0),
                "parent={parent:?}: must not look up sharing indicators"
            );
        }

        // A real occluder in front of a pill fails closed before inspecting the pill.
        let front_occluder = win(30, 200, (200.0, 200.0, 100.0, 100.0), 0, true, 1.0);
        assert_eq!(
            check_unoccluded_with(
                &target,
                &display,
                &[front_occluder, pill, target.clone()],
                |_| false,
                || panic!("visibleFrame must not be read"),
                |_| panic!("window_parent must not be read after an earlier occluder"),
                |_| panic!("indicators_in must not be read after an earlier occluder"),
                || panic!("all_indicators must not be read after an earlier occluder"),
            ),
            Err(SkipReason::Occluded(OcclusionReason::Window { layer: 0 }))
        );
    }

    #[test]
    fn visible_frame_converts_appkit_to_cg_and_rejects_mismatched_frames() {
        use crate::permissions::dock::Rect;
        let display = bounds(0.0, 0.0, 1920.0, 1080.0);
        let bottom_dock = Screen {
            frame: Rect::new(0.0, 0.0, 1920.0, 1080.0),
            visible: Rect::new(0.0, 89.0, 1920.0, 961.0),
        };
        assert_eq!(
            visible_frame_in_cg_coords(bottom_dock, &display),
            Some(bounds(0.0, 30.0, 1920.0, 961.0))
        );
        let left_dock = Screen {
            frame: Rect::new(0.0, 0.0, 1920.0, 1080.0),
            visible: Rect::new(70.0, 0.0, 1850.0, 1055.0),
        };
        assert_eq!(
            visible_frame_in_cg_coords(left_dock, &display),
            Some(bounds(70.0, 25.0, 1850.0, 1055.0))
        );
        let wrong_size = Screen {
            frame: Rect::new(0.0, 0.0, 1440.0, 900.0),
            visible: Rect::new(0.0, 70.0, 1440.0, 805.0),
        };
        assert_eq!(visible_frame_in_cg_coords(wrong_size, &display), None);
        let overflowing = Screen {
            frame: Rect::new(0.0, 0.0, 1920.0, 1080.0),
            visible: Rect::new(0.0, -10.0, 1920.0, 1090.0),
        };
        assert_eq!(visible_frame_in_cg_coords(overflowing, &display), None);
    }

    #[test]
    fn verify_unchanged_and_skip_attempt_report_clear_reasons() {
        let seen = win(10, 100, (100.0, 100.0, 400.0, 300.0), 0, true, 1.0);
        assert_eq!(
            verify_unchanged(&seen, Some(seen.clone())),
            Ok(seen.clone())
        );
        assert_eq!(verify_unchanged(&seen, None), Err(SkipReason::Stale));
        let moved = win(10, 100, (120.0, 100.0, 400.0, 300.0), 0, true, 1.0);
        assert_eq!(verify_unchanged(&seen, Some(moved)), Err(SkipReason::Stale));

        let (declined, declined_timings) = try_crop_window(
            &seen,
            Instant::now(),
            true,
            Path::new("/var/tmp/sockdir"),
            Path::new("/var/tmp/sockdir/stage/frame.png"),
            None,
            Instant::now() + Duration::from_secs(5),
        )
        .err()
        .expect("off-space candidate must be skipped");
        assert_eq!(declined, SkipReason::OffSpace);
        assert_eq!(declined_timings, StepTimings::default());

        let (expired, expired_timings) = try_crop_window(
            &seen,
            Instant::now(),
            false,
            Path::new("/var/tmp/sockdir"),
            Path::new("/var/tmp/sockdir/stage/frame.png"),
            None,
            Instant::now() - Duration::from_millis(1),
        )
        .err()
        .expect("expired deadline must short-circuit");
        assert_eq!(expired, SkipReason::TimedOut);
        assert_eq!(expired_timings, StepTimings::default());

        for (reason, expected, expected_outcome) in [
            (
                SkipReason::Occluded(OcclusionReason::Window { layer: 0 }),
                "occluded: layer 0",
                AttemptOutcome::Skipped,
            ),
            (
                SkipReason::Occluded(OcclusionReason::DockStrip),
                "occluded: dock",
                AttemptOutcome::Skipped,
            ),
            (
                SkipReason::Occluded(OcclusionReason::DockVisibleFrameUnavailable),
                "occluded: dock_visible_frame_unavailable",
                AttemptOutcome::Skipped,
            ),
            (
                SkipReason::InvalidFrame,
                "invalid_frame",
                AttemptOutcome::Skipped,
            ),
            (
                SkipReason::ScaleMismatch,
                "scale_mismatch",
                AttemptOutcome::Skipped,
            ),
            (SkipReason::Stale, "stale", AttemptOutcome::Skipped),
            (declined, "off_space", AttemptOutcome::Skipped),
            (expired, "timed_out", AttemptOutcome::SkippedBudget),
        ] {
            let attempt = skip_attempt(reason, 2);
            assert_eq!(attempt.backend, "shared_display");
            assert_eq!(attempt.ms, 2);
            assert_eq!(attempt.outcome, expected_outcome);
            assert!(!attempt.retake);
            assert_eq!(attempt.detail.as_deref(), Some(expected));
        }
    }

    #[test]
    fn crop_window_from_png_handles_1x_2x_and_rejects_mismatches() {
        let png_1x = encode_rgba_png(100, 80, |x, y| [x as u8, y as u8, 42, 255]);
        let display = WindowBounds {
            x: 0.0,
            y: 0.0,
            width: 100.0,
            height: 80.0,
        };
        let local = WindowBounds {
            x: 10.0,
            y: 20.0,
            width: 30.0,
            height: 25.0,
        };
        let cropped = crop_window_from_png(&png_1x, &display, Some(1.0), &local).unwrap();
        assert_eq!(cropped.native, (30, 25));
        let frame = cropped.image;
        assert_eq!((frame.width, frame.height), (30, 25));
        assert_eq!(&frame.pixels[0..4], &[10, 20, 42, 255]);
        let last = ((24 * 30) + 29) * 4;
        assert_eq!(&frame.pixels[last..last + 4], &[39, 44, 42, 255]);

        let png_2x = encode_rgba_png(200, 160, |x, y| [x as u8, y as u8, 99, 255]);
        let cropped_2x = crop_window_from_png(&png_2x, &display, Some(2.0), &local).unwrap();
        assert_eq!(cropped_2x.native, (60, 50));
        let frame_2x = cropped_2x.image;
        assert_eq!(&frame_2x.pixels[0..4], &[20, 40, 99, 255]);

        assert_eq!(
            crop_window_from_png(&png_1x, &display, Some(2.0), &local).err(),
            Some(SkipReason::ScaleMismatch)
        );
        let oob = WindowBounds {
            x: 80.0,
            y: 0.0,
            width: 30.0,
            height: 20.0,
        };
        assert_eq!(
            crop_window_from_png(&png_1x, &display, Some(1.0), &oob).err(),
            Some(SkipReason::InvalidFrame)
        );
        assert_eq!(
            crop_window_from_png(b"not a png", &display, Some(1.0), &local).err(),
            Some(SkipReason::InvalidFrame)
        );
        let wrong_display = WindowBounds {
            x: 0.0,
            y: 0.0,
            width: 120.0,
            height: 80.0,
        };
        assert_eq!(
            crop_window_from_png(&png_1x, &wrong_display, Some(1.0), &local).err(),
            Some(SkipReason::ScaleMismatch)
        );
    }

    #[test]
    fn read_verified_png_enforces_containment_ownership_mode_and_no_symlinks() {
        let uid = unsafe { libc::geteuid() };
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("sockdir");
        let sub = root.join("stage").join("c1");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::set_permissions(root.join("stage"), std::fs::Permissions::from_mode(0o750))
            .unwrap();
        std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o750)).unwrap();

        let good = sub.join("frame.png");
        let payload = b"\x89PNG\r\n\x1a\npayload";
        std::fs::write(&good, payload).unwrap();
        std::fs::set_permissions(&good, std::fs::Permissions::from_mode(0o640)).unwrap();

        assert_eq!(
            read_verified_png(&root, &good, uid).as_deref(),
            Some(payload.as_slice())
        );
        assert!(read_verified_png(&root, &good, uid.wrapping_add(1)).is_none());

        // Direct child of root (depth < 2) is rejected.
        let shallow = root.join("frame.png");
        std::fs::write(&shallow, payload).unwrap();
        std::fs::set_permissions(&shallow, std::fs::Permissions::from_mode(0o640)).unwrap();
        assert!(read_verified_png(&root, &shallow, uid).is_none());

        // Traversal and outside paths are rejected.
        assert!(
            read_verified_png(&root, &sub.join("..").join("c1").join("frame.png"), uid).is_none()
        );
        assert!(read_verified_png(&root, &tmp.path().join("frame.png"), uid).is_none());

        // Symlink file and symlink directory are rejected.
        let file_link = sub.join("link.png");
        symlink(&good, &file_link).unwrap();
        assert!(read_verified_png(&root, &file_link, uid).is_none());
        let dir_link = root.join("linkstage");
        symlink(root.join("stage"), &dir_link).unwrap();
        assert!(read_verified_png(&root, &dir_link.join("c1").join("frame.png"), uid).is_none());

        // Hardlink (nlink > 1) is rejected.
        let hard = sub.join("hard.png");
        std::fs::hard_link(&good, &hard).unwrap();
        assert!(read_verified_png(&root, &good, uid).is_none());
        std::fs::remove_file(&hard).unwrap();

        // Empty file is rejected.
        let empty = sub.join("empty.png");
        std::fs::write(&empty, b"").unwrap();
        std::fs::set_permissions(&empty, std::fs::Permissions::from_mode(0o640)).unwrap();
        assert!(read_verified_png(&root, &empty, uid).is_none());

        // Group-writable file and group-writable directory are rejected.
        std::fs::set_permissions(&good, std::fs::Permissions::from_mode(0o660)).unwrap();
        assert!(read_verified_png(&root, &good, uid).is_none());
        std::fs::set_permissions(&good, std::fs::Permissions::from_mode(0o640)).unwrap();
        std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o770)).unwrap();
        assert!(read_verified_png(&root, &good, uid).is_none());
    }

    #[test]
    fn dock_executable_path_matches_exact_system_binary_only() {
        assert!(is_dock_executable_path(
            "/System/Library/CoreServices/Dock.app/Contents/MacOS/Dock"
        ));
        for rejected in [
            "",
            "Dock",
            "/Applications/Dock.app/Contents/MacOS/Dock",
            "/System/Library/CoreServices/Dock.app",
            "/System/Library/CoreServices/Dock.app/Contents/MacOS/Dock/",
            "/System/Library/CoreServices/Dock.app/Contents/MacOS/DockHelper",
            "/System/Library/CoreServices/dock.app/Contents/MacOS/Dock",
            "/tmp/System/Library/CoreServices/Dock.app/Contents/MacOS/Dock",
            "System/Library/CoreServices/Dock.app/Contents/MacOS/Dock",
        ] {
            assert!(!is_dock_executable_path(rejected), "{rejected}");
        }
        assert!(!is_dock_process(0));
        assert!(!is_dock_process(-1));
    }

    #[test]
    fn visible_frame_cache_hits_expires_prevents_promotion_and_fences_invalidation() {
        use crate::permissions::dock::Rect;
        use std::cell::Cell;
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            mpsc,
        };

        assert!(!visible_frame_is_observer_backed(false, false));
        assert!(!visible_frame_is_observer_backed(true, false));
        assert!(!visible_frame_is_observer_backed(false, true));
        assert!(visible_frame_is_observer_backed(true, true));

        let fallback_ttl = VISIBLE_FRAME_CACHE_TTL;
        let observer_ttl = visible_frame_entry_ttl(true, true);
        assert_eq!(visible_frame_entry_ttl(false, false), fallback_ttl);
        assert_eq!(visible_frame_entry_ttl(true, false), fallback_ttl);
        assert_eq!(visible_frame_entry_ttl(false, true), fallback_ttl);
        assert!(
            observer_ttl >= Duration::from_secs(255) && observer_ttl <= Duration::from_secs(345)
        );

        let display = bounds(0.0, 0.0, 1920.0, 1080.0);
        let screen_a = Screen {
            frame: Rect::new(0.0, 0.0, 1920.0, 1080.0),
            visible: Rect::new(0.0, 80.0, 1920.0, 970.0),
        };
        let expected_a = bounds(0.0, 30.0, 1920.0, 970.0);
        let screen_b = Screen {
            frame: Rect::new(0.0, 0.0, 1920.0, 1080.0),
            visible: Rect::new(0.0, 60.0, 1920.0, 990.0),
        };
        let expected_b = bounds(0.0, 30.0, 1920.0, 990.0);
        let wrong_screen = Screen {
            frame: Rect::new(0.0, 0.0, 1440.0, 900.0),
            visible: Rect::new(0.0, 70.0, 1440.0, 805.0),
        };

        let cache = Mutex::new(VisibleFrameCache::new());
        let flights = VisibleFrameFlights::new();
        let t0 = Instant::now();
        let clock = Cell::new(t0);
        let future = || Instant::now() + Duration::from_secs(60);

        // Expired deadline returns TimedOut without probing graphic access or fetching.
        assert_eq!(
            visible_frame_with_flight(
                &cache,
                &flights,
                &display,
                Some(500),
                true,
                Instant::now() - Duration::from_millis(1),
                || clock.get(),
                || panic!("expired caller must not check graphic access"),
                |_, _, _| panic!("expired caller must not fetch"),
            ),
            Bounded::TimedOut
        );

        // No graphic access returns Ready(None) without fetching.
        assert_eq!(
            visible_frame_with_flight(
                &cache,
                &flights,
                &display,
                Some(500),
                true,
                future(),
                || clock.get(),
                || false,
                |_, _, _| panic!("must not fetch without graphic access"),
            ),
            Bounded::Ready(None)
        );

        // Failed fetch (`None`) and mismatched screen frame are not cached.
        assert_eq!(
            visible_frame_with_flight(
                &cache,
                &flights,
                &display,
                Some(500),
                true,
                future(),
                || clock.get(),
                || true,
                |_, _, _| None,
            ),
            Bounded::Ready(None)
        );
        assert!(lock_visible_frame_cache(&cache).entry.is_none());
        assert_eq!(
            visible_frame_with_flight(
                &cache,
                &flights,
                &display,
                Some(500),
                true,
                future(),
                || clock.get(),
                || true,
                |_, _, _| Some(wrong_screen),
            ),
            Bounded::Ready(None)
        );
        assert!(lock_visible_frame_cache(&cache).entry.is_none());

        // Fetch returning `None` after the deadline expired classifies as TimedOut.
        let short_deadline = Instant::now() + Duration::from_millis(10);
        assert_eq!(
            visible_frame_with_flight(
                &cache,
                &flights,
                &display,
                Some(500),
                true,
                short_deadline,
                || clock.get(),
                || true,
                |_, _, _| {
                    std::thread::sleep(Duration::from_millis(20));
                    None
                },
            ),
            Bounded::TimedOut
        );

        // Slow fetch stamps pre-fetch `started_at` and an unobserved entry is NOT promoted
        // to the 300 s observer-backed TTL when observers later become ready.
        assert_eq!(
            visible_frame_with_flight(
                &cache,
                &flights,
                &display,
                None,
                false,
                future(),
                || clock.get(),
                || true,
                |_, _, _| {
                    clock.set(t0 + Duration::from_secs(2));
                    Some(screen_a)
                },
            ),
            Bounded::Ready(Some(expected_a.clone()))
        );
        assert_eq!(
            lock_visible_frame_cache(&cache).entry.map(|e| e.fetched_at),
            Some(t0)
        );
        // Prewarmed entry (`dock_pid: None`) serves a concrete `dock_pid` with zero fetch.
        clock.set(t0 + fallback_ttl - Duration::from_millis(1));
        assert_eq!(
            visible_frame_with_flight(
                &cache,
                &flights,
                &display,
                Some(500),
                true,
                future(),
                || clock.get(),
                || panic!("warm hit must skip graphic access"),
                |_, _, _| panic!("warm hit must not fetch"),
            ),
            Bounded::Ready(Some(expected_a.clone()))
        );
        // At `t0 + fallback_ttl`, the unobserved entry expires even with `observer_backed = true`.
        clock.set(t0 + fallback_ttl);
        let t1 = clock.get();
        assert_eq!(
            visible_frame_with_flight(
                &cache,
                &flights,
                &display,
                Some(500),
                true,
                future(),
                || clock.get(),
                || true,
                |_, _, _| Some(screen_b),
            ),
            Bounded::Ready(Some(expected_b.clone()))
        );

        // Observer-backed entry stays warm past the 5 s fallback TTL.
        clock.set(t1 + Duration::from_secs(120));
        assert_eq!(
            visible_frame_with_flight(
                &cache,
                &flights,
                &display,
                Some(500),
                true,
                future(),
                || clock.get(),
                || panic!("warm hit must skip graphic access"),
                |_, _, _| panic!("observer-backed entry must remain warm"),
            ),
            Bounded::Ready(Some(expected_b.clone()))
        );

        // Different `dock_pid` (e.g. Dock restart) invalidates immediately and re-fetches.
        let mut fetches = 0usize;
        assert_eq!(
            visible_frame_with_flight(
                &cache,
                &flights,
                &display,
                Some(501),
                true,
                future(),
                || clock.get(),
                || true,
                |_, _, _| {
                    fetches += 1;
                    Some(screen_a)
                },
            ),
            Bounded::Ready(Some(expected_a.clone()))
        );
        assert_eq!(fetches, 1);

        // Clock regression (`now < fetched_at`) invalidates and re-fetches.
        clock.set(t1);
        assert_eq!(
            visible_frame_with_flight(
                &cache,
                &flights,
                &display,
                Some(501),
                true,
                future(),
                || clock.get(),
                || true,
                |_, _, _| Some(screen_b),
            ),
            Bounded::Ready(Some(expected_b.clone()))
        );

        // Mismatched display frame invalidates the cache (advancing generation)
        // and fetches a fresh matching frame.
        let gen_before_mismatch = lock_visible_frame_cache(&cache).generation;
        let display_small = bounds(0.0, 0.0, 1440.0, 900.0);
        assert_eq!(
            visible_frame_with_flight(
                &cache,
                &flights,
                &display_small,
                Some(501),
                true,
                future(),
                || clock.get(),
                || true,
                |generation, _, _| {
                    assert_eq!(generation, gen_before_mismatch.wrapping_add(1));
                    Some(wrong_screen)
                },
            ),
            Bounded::Ready(Some(bounds(0.0, 25.0, 1440.0, 805.0)))
        );

        // Concurrent invalidation during an in-flight fetch blocks stale writeback.
        let shared = Arc::new(Mutex::new(VisibleFrameCache::new()));
        let shared_flights = Arc::new(VisibleFrameFlights::new());
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let calls = Arc::new(AtomicUsize::new(0));
        let s_bg = Arc::clone(&shared);
        let f_bg = Arc::clone(&shared_flights);
        let c_bg = Arc::clone(&calls);
        let d_bg = display.clone();
        let handle = std::thread::spawn(move || {
            visible_frame_with_flight(
                &s_bg,
                &f_bg,
                &d_bg,
                Some(500),
                true,
                Instant::now() + Duration::from_secs(5),
                move || t0,
                || true,
                move |_, _, _| {
                    c_bg.fetch_add(1, Ordering::SeqCst);
                    entered_tx.send(()).unwrap();
                    release_rx.recv_timeout(Duration::from_secs(2)).unwrap();
                    Some(screen_a)
                },
            )
        });
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        lock_visible_frame_cache(&shared).invalidate();
        release_tx.send(()).unwrap();
        assert_eq!(handle.join().unwrap(), Bounded::Ready(Some(expected_a)));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(lock_visible_frame_cache(&shared).entry.is_none());
    }

    #[test]
    fn visible_frame_single_flight_coalesces_and_times_out_followers() {
        use crate::permissions::dock::Rect;
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            mpsc,
        };

        let display = bounds(0.0, 0.0, 1920.0, 1080.0);
        let screen = Screen {
            frame: Rect::new(0.0, 0.0, 1920.0, 1080.0),
            visible: Rect::new(0.0, 80.0, 1920.0, 970.0),
        };
        let expected = bounds(0.0, 30.0, 1920.0, 970.0);
        let cache = Arc::new(Mutex::new(VisibleFrameCache::new()));
        let flights = Arc::new(VisibleFrameFlights::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();

        let c1 = Arc::clone(&cache);
        let f1 = Arc::clone(&flights);
        let n1 = Arc::clone(&calls);
        let d1 = display.clone();
        let leader = std::thread::spawn(move || {
            visible_frame_with_flight(
                &c1,
                &f1,
                &d1,
                Some(500),
                true,
                Instant::now() + Duration::from_secs(5),
                Instant::now,
                || true,
                move |_, _, _| {
                    n1.fetch_add(1, Ordering::SeqCst);
                    entered_tx.send(()).unwrap();
                    release_rx.recv_timeout(Duration::from_secs(2)).unwrap();
                    Some(screen)
                },
            )
        });
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        let c2 = Arc::clone(&cache);
        let f2 = Arc::clone(&flights);
        let d2 = display.clone();
        let follower = std::thread::spawn(move || {
            visible_frame_with_flight(
                &c2,
                &f2,
                &d2,
                Some(500),
                true,
                Instant::now() + Duration::from_secs(5),
                Instant::now,
                || true,
                |_, _, _| panic!("coalesced follower must not invoke fetch"),
            )
        });

        let timed_out = visible_frame_with_flight(
            &cache,
            &flights,
            &display,
            Some(500),
            true,
            Instant::now() + Duration::from_millis(20),
            Instant::now,
            || true,
            |_, _, _| panic!("timed-out follower must not invoke fetch"),
        );
        assert_eq!(timed_out, Bounded::TimedOut);

        release_tx.send(()).unwrap();
        assert_eq!(
            leader.join().unwrap(),
            Bounded::Ready(Some(expected.clone()))
        );
        assert_eq!(follower.join().unwrap(), Bounded::Ready(Some(expected)));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn visible_frame_global_cache_invalidates_on_display_workspace_space_and_lock_events() {
        use crate::permissions::dock::Rect;

        let _serial = crate::windows::WINDOW_CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let sample = CachedVisibleFrame {
            fetched_at: Instant::now(),
            screen: Screen {
                frame: Rect::new(0.0, 0.0, 1600.0, 1200.0),
                visible: Rect::new(0.0, 80.0, 1600.0, 1090.0),
            },
            dock_pid: Some(500),
            observer_backed: true,
        };
        let seed = || {
            let mut guard = lock_visible_frame_cache(visible_frame_cache());
            guard.entry = Some(sample);
            guard.generation
        };
        let assert_cleared = |label: &str, gen_before: u64| {
            let guard = lock_visible_frame_cache(visible_frame_cache());
            assert!(
                guard.entry.is_none(),
                "{label} must clear visibleFrame cache"
            );
            assert!(
                guard.generation.wrapping_sub(gen_before) >= 1,
                "{label} must advance visibleFrame cache generation"
            );
        };

        let g = seed();
        crate::os::screen::report_display_change_for_test();
        assert_cleared("displays_changed", g);

        for note in [
            "NSWorkspaceDidHideApplicationNotification",
            "NSWorkspaceDidTerminateApplicationNotification",
            "NSWorkspaceSessionDidBecomeActiveNotification",
            "NSWorkspaceSessionDidResignActiveNotification",
        ] {
            let g = seed();
            crate::apps::handle_workspace_invalidation_notification(note);
            assert_cleared(note, g);
        }

        let g = seed();
        crate::input::skylight::invalidate_space_cache();
        assert_cleared("invalidate_space_cache", g);

        let g = seed();
        crate::session::handle_screen_lock_invalidation();
        assert_cleared("handle_screen_lock_invalidation", g);

        // `NSApplicationDidChangeScreenParametersNotification` is registered
        // with `queue: None` and invalidates synchronously on the posting thread.
        register_screen_parameters_observer();
        let g = seed();
        let center = unsafe { objc2_foundation::NSNotificationCenter::defaultCenter() };
        let name = objc2_foundation::NSString::from_str(
            "NSApplicationDidChangeScreenParametersNotification",
        );
        unsafe { center.postNotificationName_object(&name, None) };
        assert_cleared("NSApplicationDidChangeScreenParametersNotification", g);
    }

    #[test]
    fn visible_frame_single_flight_converts_per_caller_and_invalidates_on_frame_mismatch() {
        use crate::permissions::dock::Rect;
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            mpsc,
        };

        let display_a = bounds(0.0, 0.0, 1920.0, 1080.0);
        let screen_a = Screen {
            frame: Rect::new(0.0, 0.0, 1920.0, 1080.0),
            visible: Rect::new(0.0, 80.0, 1920.0, 970.0),
        };
        let expected_a = bounds(0.0, 30.0, 1920.0, 970.0);

        let display_b = bounds(0.0, 0.0, 1440.0, 900.0);
        let screen_b = Screen {
            frame: Rect::new(0.0, 0.0, 1440.0, 900.0),
            visible: Rect::new(0.0, 70.0, 1440.0, 805.0),
        };
        let expected_b = bounds(0.0, 25.0, 1440.0, 805.0);

        // Case 1: leader has `display_a`, follower has `display_b`, fetch returns `screen_a`.
        // Each caller converts against its own `display_frame` after coalescing.
        let cache = Arc::new(Mutex::new(VisibleFrameCache::new()));
        let flights = Arc::new(VisibleFrameFlights::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();

        let (c1, f1, n1, d1) = (
            Arc::clone(&cache),
            Arc::clone(&flights),
            Arc::clone(&calls),
            display_a.clone(),
        );
        let leader = std::thread::spawn(move || {
            visible_frame_with_flight(
                &c1,
                &f1,
                &d1,
                Some(500),
                true,
                Instant::now() + Duration::from_secs(5),
                Instant::now,
                || true,
                move |_, _, _| {
                    n1.fetch_add(1, Ordering::SeqCst);
                    entered_tx.send(()).unwrap();
                    release_rx.recv_timeout(Duration::from_secs(2)).unwrap();
                    Some(screen_a)
                },
            )
        });
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        let (c2, f2, d2) = (Arc::clone(&cache), Arc::clone(&flights), display_b.clone());
        let follower = std::thread::spawn(move || {
            visible_frame_with_flight(
                &c2,
                &f2,
                &d2,
                Some(500),
                true,
                Instant::now() + Duration::from_secs(5),
                Instant::now,
                || true,
                |_, _, _| panic!("coalesced follower with different frame must not fetch"),
            )
        });
        let wait_deadline = Instant::now() + Duration::from_secs(2);
        while flights.flight_holders(&()) < 4 {
            assert!(Instant::now() < wait_deadline);
            std::thread::yield_now();
        }
        release_tx.send(()).unwrap();
        assert_eq!(leader.join().unwrap(), Bounded::Ready(Some(expected_a)));
        assert_eq!(follower.join().unwrap(), Bounded::Ready(None));
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // `lookup_mut` with a mismatched `display_frame` clears the entry and bumps generation.
        {
            let mut guard = lock_visible_frame_cache(&cache);
            let gen_before = guard.generation;
            assert!(guard.entry.is_some());
            assert_eq!(
                guard.lookup_mut(&display_b, Some(500), true, Instant::now()),
                None
            );
            assert!(guard.entry.is_none());
            assert_eq!(guard.generation, gen_before.wrapping_add(1));
        }

        // Case 2: leader has stale `display_a`, follower has `display_b`, fetch returns `screen_b`.
        let calls2 = Arc::new(AtomicUsize::new(0));
        let (entered_tx2, entered_rx2) = mpsc::channel();
        let (release_tx2, release_rx2) = mpsc::channel();
        let (c1, f1, n1, d1) = (
            Arc::clone(&cache),
            Arc::clone(&flights),
            Arc::clone(&calls2),
            display_a,
        );
        let leader2 = std::thread::spawn(move || {
            visible_frame_with_flight(
                &c1,
                &f1,
                &d1,
                Some(500),
                true,
                Instant::now() + Duration::from_secs(5),
                Instant::now,
                || true,
                move |_, _, _| {
                    n1.fetch_add(1, Ordering::SeqCst);
                    entered_tx2.send(()).unwrap();
                    release_rx2.recv_timeout(Duration::from_secs(2)).unwrap();
                    Some(screen_b)
                },
            )
        });
        entered_rx2.recv_timeout(Duration::from_secs(2)).unwrap();

        let (c2, f2, d2) = (Arc::clone(&cache), Arc::clone(&flights), display_b);
        let follower2 = std::thread::spawn(move || {
            visible_frame_with_flight(
                &c2,
                &f2,
                &d2,
                Some(500),
                true,
                Instant::now() + Duration::from_secs(5),
                Instant::now,
                || true,
                |_, _, _| panic!("coalesced follower must not fetch"),
            )
        });
        let wait_deadline = Instant::now() + Duration::from_secs(2);
        while flights.flight_holders(&()) < 4 {
            assert!(Instant::now() < wait_deadline);
            std::thread::yield_now();
        }
        release_tx2.send(()).unwrap();
        assert_eq!(leader2.join().unwrap(), Bounded::Ready(None));
        assert_eq!(follower2.join().unwrap(), Bounded::Ready(Some(expected_b)));
        assert_eq!(calls2.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn visible_frame_bare_runloop_stays_on_fallback_ttl_even_with_nsapp() {
        use crate::ax::main_thread::appkit_event_loop_running_for;
        use crate::permissions::dock::Rect;
        use std::cell::Cell;

        // Simulate `cua-driver serve --no-overlay` after a modal permissions
        // panel initialized a driver-owned `NSApp`: one active `CFRunLoopRun`
        // loop, zero active `[NSApp run]` loops, `NSApp` non-nil, unstalled.
        let bare_runloop_observer_backed = visible_frame_is_observer_backed(
            true,
            appkit_event_loop_running_for(true, 1, 0, true, 0),
        );
        assert!(!bare_runloop_observer_backed);
        assert_eq!(
            visible_frame_entry_ttl(bare_runloop_observer_backed, bare_runloop_observer_backed),
            VISIBLE_FRAME_CACHE_TTL
        );

        // Contrast with an active driver-owned `[NSApp run]` and host-owned `NSApp`.
        let appkit_observer_backed = visible_frame_is_observer_backed(
            true,
            appkit_event_loop_running_for(true, 1, 1, true, 0),
        );
        let host_observer_backed = visible_frame_is_observer_backed(
            true,
            appkit_event_loop_running_for(false, 0, 0, true, 0),
        );
        assert!(appkit_observer_backed);
        assert!(host_observer_backed);
        assert!(
            visible_frame_entry_ttl(appkit_observer_backed, appkit_observer_backed)
                >= Duration::from_secs(255)
        );
        assert!(
            visible_frame_entry_ttl(host_observer_backed, host_observer_backed)
                >= Duration::from_secs(255)
        );

        let display = bounds(0.0, 0.0, 1920.0, 1080.0);
        let screen = Screen {
            frame: Rect::new(0.0, 0.0, 1920.0, 1080.0),
            visible: Rect::new(0.0, 80.0, 1920.0, 970.0),
        };
        let expected = bounds(0.0, 30.0, 1920.0, 970.0);
        let cache = Mutex::new(VisibleFrameCache::new());
        let flights = VisibleFrameFlights::new();
        let t0 = Instant::now();
        let clock = Cell::new(t0);
        let future = || Instant::now() + Duration::from_secs(60);

        let mut fetches = 0usize;
        assert_eq!(
            visible_frame_with_flight(
                &cache,
                &flights,
                &display,
                Some(500),
                bare_runloop_observer_backed,
                future(),
                || clock.get(),
                || true,
                |_, _, _| {
                    fetches += 1;
                    Some(screen)
                },
            ),
            Bounded::Ready(Some(expected.clone()))
        );
        assert_eq!(fetches, 1);

        // Still warm just before 5 s fallback TTL.
        clock.set(t0 + VISIBLE_FRAME_CACHE_TTL - Duration::from_millis(1));
        assert_eq!(
            visible_frame_with_flight(
                &cache,
                &flights,
                &display,
                Some(500),
                bare_runloop_observer_backed,
                future(),
                || clock.get(),
                || panic!("must hit within 5 s fallback TTL"),
                |_, _, _| panic!("must not fetch within 5 s fallback TTL"),
            ),
            Bounded::Ready(Some(expected.clone()))
        );

        // Expires at 5 s fallback TTL (never granted 300 s observer-backed TTL).
        clock.set(t0 + VISIBLE_FRAME_CACHE_TTL);
        assert_eq!(
            visible_frame_with_flight(
                &cache,
                &flights,
                &display,
                Some(500),
                bare_runloop_observer_backed,
                future(),
                || clock.get(),
                || true,
                |_, _, _| {
                    fetches += 1;
                    Some(screen)
                },
            ),
            Bounded::Ready(Some(expected))
        );
        assert_eq!(fetches, 2);
    }

    #[test]
    fn visible_frame_prewarmed_entry_binds_dock_pid_on_first_hit() {
        use crate::permissions::dock::Rect;

        let display = bounds(0.0, 0.0, 1920.0, 1080.0);
        let screen_a = Screen {
            frame: Rect::new(0.0, 0.0, 1920.0, 1080.0),
            visible: Rect::new(0.0, 80.0, 1920.0, 970.0),
        };
        let expected_a = bounds(0.0, 30.0, 1920.0, 970.0);
        let screen_b = Screen {
            frame: Rect::new(0.0, 0.0, 1920.0, 1080.0),
            visible: Rect::new(0.0, 60.0, 1920.0, 990.0),
        };
        let expected_b = bounds(0.0, 30.0, 1920.0, 990.0);
        let t0 = Instant::now();

        let mut cache = VisibleFrameCache::new();
        cache.store_if_current(
            0,
            CachedVisibleFrame {
                fetched_at: t0,
                screen: screen_a,
                dock_pid: None,
                observer_backed: true,
            },
        );
        // Lookup with `None` leaves `dock_pid` unbound.
        assert_eq!(
            cache.lookup_mut(&display, None, true, t0),
            Some(expected_a.clone())
        );
        assert_eq!(cache.entry.unwrap().dock_pid, None);

        // First concrete `dock_pid` hit stamps the stored entry.
        assert_eq!(
            cache.lookup_mut(&display, Some(500), true, t0 + Duration::from_secs(1)),
            Some(expected_a.clone())
        );
        assert_eq!(cache.entry.unwrap().dock_pid, Some(500));

        // Same `dock_pid` continues to hit.
        assert_eq!(
            cache.lookup_mut(&display, Some(500), true, t0 + Duration::from_secs(2)),
            Some(expected_a)
        );

        // Dock restart (new PID) immediately invalidates and triggers a fresh fetch.
        let gen_before = cache.generation;
        let shared = Mutex::new(cache);
        let flights = VisibleFrameFlights::new();
        let mut fetches = 0usize;
        assert_eq!(
            visible_frame_with_flight(
                &shared,
                &flights,
                &display,
                Some(501),
                true,
                Instant::now() + Duration::from_secs(60),
                || t0 + Duration::from_secs(3),
                || true,
                |generation, _, _| {
                    assert_eq!(generation, gen_before.wrapping_add(1));
                    fetches += 1;
                    Some(screen_b)
                },
            ),
            Bounded::Ready(Some(expected_b))
        );
        assert_eq!(fetches, 1);
        assert_eq!(
            lock_visible_frame_cache(&shared).entry.unwrap().dock_pid,
            Some(501)
        );

        // Expired prewarmed entry does not bind `dock_pid`.
        let mut expired_cache = VisibleFrameCache::new();
        expired_cache.store_if_current(
            0,
            CachedVisibleFrame {
                fetched_at: t0,
                screen: screen_a,
                dock_pid: None,
                observer_backed: false,
            },
        );
        assert_eq!(
            expired_cache.lookup_mut(&display, Some(600), true, t0 + VISIBLE_FRAME_CACHE_TTL),
            None
        );
        assert_eq!(expired_cache.entry.unwrap().dock_pid, None);
    }

    #[test]
    fn try_crop_window_honors_deadline_at_entry_and_each_stage() {
        use std::cell::Cell;

        let target = win(10, 100, (10.0, 20.0, 30.0, 25.0), 0, true, 1.0);
        let main_display = displays::Display {
            id: 1,
            main: true,
            frame: bounds(0.0, 0.0, 100.0, 80.0),
            scale: Some(1.0),
            mirrored: false,
        };
        let png = encode_rgba_png(100, 80, |_, _| [1, 2, 3, 255]);
        let t0 = Instant::now();
        let deadline = t0 + Duration::from_secs(1);

        // Expire at entry: zero lookups invoked.
        let tracker = StepTracker::new();
        assert_eq!(
            try_crop_window_with(
                &target,
                false,
                deadline,
                || deadline,
                &tracker,
                false,
                |_| panic!("must not query displays after deadline"),
                |_, _| panic!("must not query parent after deadline"),
                || panic!("must not read PNG after deadline"),
                |_| panic!("must not query on-screen windows after deadline"),
                |_, _, _, _| panic!("must not check occlusion after deadline"),
                |_, _| panic!("must not check open/save panel after deadline"),
            )
            .err(),
            Some(SkipReason::TimedOut)
        );

        // Expire immediately after each stage and confirm later stages do not run.
        for expire_stage in 1..=6u8 {
            let clock = Cell::new(t0);
            let tracker = StepTracker::new();
            let res = try_crop_window_with(
                &target,
                false,
                deadline,
                || clock.get(),
                &tracker,
                false,
                |_| {
                    if expire_stage == 1 {
                        clock.set(deadline);
                    }
                    Bounded::Ready(vec![main_display.clone()])
                },
                |_, _| {
                    assert!(expire_stage > 1, "parent called after displays expiry");
                    if expire_stage == 2 {
                        clock.set(deadline);
                    }
                    Bounded::Ready(Some(None))
                },
                || {
                    assert!(expire_stage > 2, "read_png called after parent expiry");
                    if expire_stage == 3 {
                        clock.set(deadline);
                    }
                    Some(png.clone())
                },
                |_| {
                    assert!(expire_stage > 3, "on_screen called after read_crop expiry");
                    if expire_stage == 4 {
                        clock.set(deadline);
                    }
                    Bounded::Ready(Arc::from([target.clone()]))
                },
                |_, _, _, _| {
                    assert!(expire_stage > 4, "occlusion called after on_screen expiry");
                    if expire_stage == 5 {
                        clock.set(deadline);
                    }
                    Ok(())
                },
                |_, _| {
                    assert!(expire_stage > 5, "panel called after occlusion expiry");
                    clock.set(deadline);
                    Bounded::Ready(false)
                },
            );
            assert_eq!(
                res.err(),
                Some(SkipReason::TimedOut),
                "stage {expire_stage}"
            );
        }

        // Bounded::TimedOut from check_unoccluded_bounded helpers maps to SkipReason::TimedOut.
        let display = bounds(0.0, 0.0, 1600.0, 1200.0);
        let big_target = win(10, 100, (100.0, 100.0, 400.0, 300.0), 0, true, 1.0);
        let dock = named_win(
            7,
            501,
            "Dock",
            "Dock",
            (0.0, 0.0, 1600.0, 1200.0),
            DOCK_WINDOW_LAYER,
        );
        assert_eq!(
            check_unoccluded_bounded(
                &big_target,
                &display,
                &[dock, big_target.clone()],
                true,
                |pid| pid == 501,
                |_| Bounded::TimedOut,
                |_| panic!("parent must not be read"),
                |_| panic!("indicators must not be read"),
                || panic!("all_indicators must not be read"),
            ),
            Err(SkipReason::TimedOut)
        );
        let pill = named_win(11, 100, "App10", "Window", (116.0, 116.0, 66.0, 20.0), 0);
        assert_eq!(
            check_unoccluded_bounded(
                &big_target,
                &display,
                &[pill.clone(), big_target.clone()],
                true,
                |_| false,
                |_| panic!("visibleFrame must not be read"),
                |_| Bounded::TimedOut,
                |_| panic!("indicators must not be read"),
                || panic!("all_indicators must not be read"),
            ),
            Err(SkipReason::TimedOut)
        );
        assert_eq!(
            check_unoccluded_bounded(
                &big_target,
                &display,
                &[pill, big_target.clone()],
                true,
                |_| false,
                |_| panic!("visibleFrame must not be read"),
                |_| Bounded::Ready(Some(Some(10))),
                |_| HashSet::new(),
                || Bounded::TimedOut,
            ),
            Err(SkipReason::TimedOut)
        );
    }

    #[test]
    fn a_staged_main_display_image_never_crops_a_secondary_window() {
        let secondary = displays::Display {
            id: 2,
            main: false,
            frame: bounds(-100., 0., 100., 80.),
            scale: Some(1.),
            mirrored: false,
        };
        let result = try_crop_window_with(
            &win(10, 100, (-90., 20., 30., 25.), 0, true, 1.),
            false,
            Instant::now() + Duration::from_secs(5),
            Instant::now,
            &StepTracker::new(),
            false,
            |_| Bounded::Ready(vec![secondary]),
            |_, _| unreachable!(),
            || unreachable!(),
            |_| unreachable!(),
            |_, _, _, _| unreachable!("must not consult the main visible frame"),
            |_, _| unreachable!(),
        );
        assert!(matches!(result, Err(SkipReason::NotMainDisplay)));
    }

    #[test]
    fn try_crop_window_answers_stale_occlusion_panel_and_verify_from_one_snapshot() {
        use std::cell::Cell;

        let target = win(10, 100, (10.0, 20.0, 30.0, 25.0), 0, true, 1.0);
        let moved = win(10, 100, (15.0, 20.0, 30.0, 25.0), 0, true, 1.0);
        let resized = win(10, 100, (10.0, 20.0, 35.0, 25.0), 0, true, 1.0);
        let other_pid = win(10, 200, (10.0, 20.0, 30.0, 25.0), 0, true, 1.0);
        let main_display = displays::Display {
            id: 1,
            main: true,
            frame: bounds(0.0, 0.0, 100.0, 80.0),
            scale: Some(1.0),
            mirrored: false,
        };
        let png = encode_rgba_png(100, 80, |_, _| [10, 20, 30, 255]);
        let deadline = Instant::now() + Duration::from_secs(5);

        // Success: the cached parent lookup runs once across repeated crops, and
        // each crop issues exactly ONE on-screen window list, which serves the
        // stale check, the occlusion check, the panel check and the post-crop
        // confirmation. The confirmed description comes from that snapshot.
        let mut parent_cache: Option<Option<Option<u32>>> = None;
        let mut underlying_parent_ipcs = 0usize;
        let on_screen_calls = Cell::new(0usize);
        for _ in 0..2 {
            let before = on_screen_calls.get();
            let snapshot_ptr = Cell::new(std::ptr::null::<WindowDescription>());
            let tracker = StepTracker::new();
            let (raw, confirmed) = try_crop_window_with(
                &target,
                false,
                deadline,
                Instant::now,
                &tracker,
                false,
                |_| Bounded::Ready(vec![main_display.clone()]),
                |_, _| {
                    let value = *parent_cache.get_or_insert_with(|| {
                        underlying_parent_ipcs += 1;
                        Some(None)
                    });
                    Bounded::Ready(value)
                },
                || {
                    assert_eq!(
                        on_screen_calls.get(),
                        before,
                        "PNG is read before the snapshot"
                    );
                    Some(png.clone())
                },
                |_| {
                    on_screen_calls.set(on_screen_calls.get() + 1);
                    Bounded::Ready(Arc::from([target.clone()]))
                },
                |seen, _, front_to_back, _| {
                    assert_eq!(seen, &target);
                    snapshot_ptr.set(front_to_back.as_ptr());
                    Ok(())
                },
                |seen, passed_deadline| {
                    assert_eq!(seen, &target);
                    assert!(
                        passed_deadline <= Instant::now() + PANEL_CHECK_MAX_WAIT
                            && passed_deadline <= deadline
                    );
                    assert!(!snapshot_ptr.get().is_null(), "panel runs after occlusion");
                    Bounded::Ready(false)
                },
            )
            .expect("crop succeeds");
            assert_eq!(on_screen_calls.get(), before + 1);
            assert_eq!(raw.native, (30, 25));
            assert_eq!(confirmed, target);
            let timings = tracker.snapshot(Instant::now());
            assert_eq!(timings.active, None);
        }
        assert_eq!(underlying_parent_ipcs, 1);
        assert_eq!(on_screen_calls.get(), 2);

        // Missing, moved, resized or re-owned in the snapshot: `Stale`, before
        // any occlusion (Dock `visibleFrame`, indicator) or panel lookup.
        let stale_lists: [Arc<[WindowDescription]>; 4] = [
            Arc::from([]),
            Arc::from([moved.clone()]),
            Arc::from([resized.clone()]),
            Arc::from([other_pid.clone()]),
        ];
        for stale_list in stale_lists {
            assert_eq!(
                try_crop_window_with(
                    &target,
                    false,
                    deadline,
                    Instant::now,
                    &StepTracker::new(),
                    false,
                    |_| Bounded::Ready(vec![main_display.clone()]),
                    |_, _| Bounded::Ready(Some(None)),
                    || Some(png.clone()),
                    |_| Bounded::Ready(stale_list),
                    |_, _, _, _| panic!("must not check occlusion for a drifted window"),
                    |_, _| panic!("must not check panel for a drifted window"),
                )
                .err(),
                Some(SkipReason::Stale)
            );
        }

        // A window that turned transparent since `seen` is refused from the
        // same snapshot.
        let faded = win(10, 100, (10.0, 20.0, 30.0, 25.0), 0, true, 0.0);
        assert_eq!(
            try_crop_window_with(
                &target,
                false,
                deadline,
                Instant::now,
                &StepTracker::new(),
                false,
                |_| Bounded::Ready(vec![main_display.clone()]),
                |_, _| Bounded::Ready(Some(None)),
                || Some(png.clone()),
                |_| Bounded::Ready(Arc::from([faded])),
                |_, _, _, _| panic!("must not check occlusion for a transparent window"),
                |_, _| panic!("must not check panel for a transparent window"),
            )
            .err(),
            Some(SkipReason::Transparent)
        );

        // Occlusion refusals pass through unchanged and skip the panel check
        // (and with it any full window-list read).
        for refusal in [
            SkipReason::Occluded(OcclusionReason::Window { layer: 3 }),
            SkipReason::Occluded(OcclusionReason::DockStrip),
            SkipReason::Occluded(OcclusionReason::DockVisibleFrameUnavailable),
            SkipReason::TimedOut,
        ] {
            assert_eq!(
                try_crop_window_with(
                    &target,
                    false,
                    deadline,
                    Instant::now,
                    &StepTracker::new(),
                    false,
                    |_| Bounded::Ready(vec![main_display.clone()]),
                    |_, _| Bounded::Ready(Some(None)),
                    || Some(png.clone()),
                    |_| Bounded::Ready(Arc::from([target.clone()])),
                    |_, _, _, _| Err(refusal),
                    |_, _| panic!("must not check panel for an occluded window"),
                )
                .err(),
                Some(refusal)
            );
        }

        // An Open/Save panel is refused after the snapshot proved it unoccluded.
        assert_eq!(
            try_crop_window_with(
                &target,
                false,
                deadline,
                Instant::now,
                &StepTracker::new(),
                false,
                |_| Bounded::Ready(vec![main_display.clone()]),
                |_, _| Bounded::Ready(Some(None)),
                || Some(png.clone()),
                |_| Bounded::Ready(Arc::from([target.clone()])),
                |_, _, _, _| Ok(()),
                |_, _| Bounded::Ready(true),
            )
            .err(),
            Some(SkipReason::OpenSavePanel)
        );
        // A panel-check timeout that hits `PANEL_CHECK_MAX_WAIT` while outer
        // capture budget remains fails closed as `PanelCheckTimedOut` (handing
        // off to native capture) instead of burning the entire 5 s deadline.
        assert_eq!(
            try_crop_window_with(
                &target,
                false,
                deadline,
                Instant::now,
                &StepTracker::new(),
                false,
                |_| Bounded::Ready(vec![main_display.clone()]),
                |_, _| Bounded::Ready(Some(None)),
                || Some(png.clone()),
                |_| Bounded::Ready(Arc::from([target.clone()])),
                |_, _, _, _| Ok(()),
                |_, _| Bounded::TimedOut,
            )
            .err(),
            Some(SkipReason::PanelCheckTimedOut)
        );
        // When the outer deadline is within `PANEL_CHECK_MAX_WAIT`, a panel
        // timeout reports `TimedOut` (no remaining budget to hand off).
        assert_eq!(
            try_crop_window_with(
                &target,
                false,
                Instant::now() + PANEL_CHECK_MAX_WAIT / 2,
                Instant::now,
                &StepTracker::new(),
                false,
                |_| Bounded::Ready(vec![main_display.clone()]),
                |_, _| Bounded::Ready(Some(None)),
                || Some(png.clone()),
                |_| Bounded::Ready(Arc::from([target.clone()])),
                |_, _, _, _| Ok(()),
                |_, _| Bounded::TimedOut,
            )
            .err(),
            Some(SkipReason::TimedOut)
        );

        // Parented, unknown-parent, off-main and timed-out lookups fail closed
        // before the PNG or the window list is touched.
        for (parent, expected) in [
            (Bounded::Ready(Some(Some(9))), SkipReason::HasParent),
            (Bounded::Ready(None), SkipReason::HasParent),
            (Bounded::TimedOut, SkipReason::TimedOut),
        ] {
            assert_eq!(
                try_crop_window_with(
                    &target,
                    false,
                    deadline,
                    Instant::now,
                    &StepTracker::new(),
                    false,
                    |_| Bounded::Ready(vec![main_display.clone()]),
                    |_, _| parent,
                    || panic!("must not read PNG"),
                    |_| panic!("must not list windows"),
                    |_, _, _, _| panic!("must not check occlusion"),
                    |_, _| panic!("must not check panel"),
                )
                .err(),
                Some(expected)
            );
        }
        let secondary = displays::Display {
            main: false,
            ..main_display.clone()
        };
        assert_eq!(
            try_crop_window_with(
                &target,
                false,
                deadline,
                Instant::now,
                &StepTracker::new(),
                false,
                |_| Bounded::Ready(vec![secondary]),
                |_, _| panic!("must not query parent"),
                || panic!("must not read PNG"),
                |_| panic!("must not list windows"),
                |_, _, _, _| panic!("must not check occlusion"),
                |_, _| panic!("must not check panel"),
            )
            .err(),
            Some(SkipReason::NotMainDisplay)
        );

        // A timed-out window list is a budget skip, never a crop.
        assert_eq!(
            try_crop_window_with(
                &target,
                false,
                deadline,
                Instant::now,
                &StepTracker::new(),
                false,
                |_| Bounded::Ready(vec![main_display.clone()]),
                |_, _| Bounded::Ready(Some(None)),
                || Some(png.clone()),
                |_| Bounded::TimedOut,
                |_, _, _, _| panic!("must not check occlusion"),
                |_, _| panic!("must not check panel"),
            )
            .err(),
            Some(SkipReason::TimedOut)
        );

        // Off-screen, transparent, non-normal-layer and off-Space candidates
        // are refused before any lookup.
        let offscreen = win(10, 100, (10.0, 20.0, 30.0, 25.0), 0, false, 1.0);
        let transparent = win(10, 100, (10.0, 20.0, 30.0, 25.0), 0, true, 0.0);
        let floating = win(10, 100, (10.0, 20.0, 30.0, 25.0), 3, true, 1.0);
        for (seen, off_space, expected) in [
            (&offscreen, false, SkipReason::OffScreen),
            (&transparent, false, SkipReason::Transparent),
            (&floating, false, SkipReason::NonNormalLayer),
            (&target, true, SkipReason::OffSpace),
        ] {
            assert_eq!(
                try_crop_window_with(
                    seen,
                    off_space,
                    deadline,
                    Instant::now,
                    &StepTracker::new(),
                    false,
                    |_| panic!("must not query displays"),
                    |_, _| panic!("must not query parent"),
                    || panic!("must not read PNG"),
                    |_| panic!("must not list windows"),
                    |_, _, _, _| panic!("must not check occlusion"),
                    |_, _| panic!("must not check panel"),
                )
                .err(),
                Some(expected)
            );
        }
    }

    #[test]
    fn one_full_window_list_serves_indicator_fallback_and_panel_check() {
        use std::cell::Cell;

        let reads = Cell::new(0usize);
        let full_list = OnceCell::new();
        let all_windows = || {
            full_list
                .get_or_init(|| {
                    reads.set(reads.get() + 1);
                    vec![win(11, 100, (116.0, 116.0, 66.0, 20.0), 0, false, 1.0)]
                })
                .as_slice()
        };
        let t0 = Instant::now();

        // An expired deadline fails closed without reading the list.
        let mut expired = Some(all_windows);
        assert_eq!(
            indicators_from_full_list(&mut expired, t0, t0),
            Bounded::TimedOut
        );
        assert_eq!(reads.get(), 0);

        // The indicator fallback reads it once (here: no theme-widget window,
        // so the pill stays unconfirmed) and a second ask fails closed.
        let mut once = Some(all_windows);
        assert_eq!(
            indicators_from_full_list(&mut once, t0, t0 + Duration::from_secs(1)),
            Bounded::Ready(HashSet::new())
        );
        assert_eq!(
            indicators_from_full_list(&mut once, t0, t0 + Duration::from_secs(1)),
            Bounded::TimedOut
        );
        assert_eq!(reads.get(), 1);

        // The panel check in the same crop reuses that list.
        assert_eq!(all_windows().len(), 1);
        assert_eq!(reads.get(), 1);
    }

    #[test]
    fn crop_runs_against_the_whole_capture_deadline() {
        // A staged-frame crop is given the whole capture deadline: cutting it
        // off early only handed a saturated WindowServer to cold native
        // captures, which then failed too.
        assert_eq!(VISIBLE_FRAME_MAX_WAIT, Duration::from_secs(2));
        assert_eq!(PANEL_CHECK_MAX_WAIT, Duration::from_secs(1));
        let gate = Arc::new(SingleFlight::new(Duration::ZERO));
        let target = win(10, 100, (10.0, 20.0, 30.0, 25.0), 0, true, 1.0);
        let outer = Instant::now() + Duration::from_secs(5);
        let (observed, _) = run_try_crop_window(&gate, &target, false, outer, |_, d, _, _| Ok(d));
        assert_eq!(observed, Ok(outer));
    }

    #[test]
    fn panel_check_respects_sub_budget_and_fails_closed() {
        use std::cell::Cell;

        let target = win(10, 100, (10.0, 20.0, 30.0, 25.0), 0, true, 1.0);
        let main_display = displays::Display {
            id: 1,
            main: true,
            frame: bounds(0.0, 0.0, 100.0, 80.0),
            scale: Some(1.0),
            mirrored: false,
        };
        let png = encode_rgba_png(100, 80, |_, _| [10, 20, 30, 255]);
        let t0 = Instant::now();
        let outer = t0 + Duration::from_secs(5);

        // 1. Sub-budget caps `is_panel` deadline to `PANEL_CHECK_MAX_WAIT` even
        //    when ~4.88 s of the 5 s capture deadline remain, and fails closed
        //    as `PanelCheckTimedOut` when the sub-budget expires.
        let clock = Cell::new(t0 + Duration::from_millis(122));
        let tracker = StepTracker::new();
        let seen_deadline = Cell::new(None);
        let err = try_crop_window_with(
            &target,
            false,
            outer,
            || clock.get(),
            &tracker,
            false,
            |_| Bounded::Ready(vec![main_display.clone()]),
            |_, _| Bounded::Ready(Some(None)),
            || Some(png.clone()),
            |_| Bounded::Ready(Arc::from([target.clone()])),
            |_, _, _, _| Ok(()),
            |_, d| {
                seen_deadline.set(Some(d));
                clock.set(d);
                Bounded::TimedOut
            },
        )
        .err();
        assert_eq!(err, Some(SkipReason::PanelCheckTimedOut));
        assert_eq!(
            seen_deadline.get(),
            Some(t0 + Duration::from_millis(122) + PANEL_CHECK_MAX_WAIT)
        );
        let timings = tracker.snapshot(clock.get());
        assert_eq!(timings.panel_ms, PANEL_CHECK_MAX_WAIT.as_millis() as u64);

        // Even a 0 ms fast-fail on a stalled panel gate carries timing details
        // and maps to `AttemptOutcome::Skipped` (handing off to native capture).
        let fast_skip = skip_attempt_with_timings(
            SkipReason::PanelCheckTimedOut,
            0,
            Some(&StepTimings::default()),
        );
        assert_eq!(fast_skip.outcome, AttemptOutcome::Skipped);
        assert_eq!(
            fast_skip.detail.as_deref(),
            Some(
                "panel_check_timed_out (displays_ms=0 parent_ms=0 panel_ms=0 winlist_ms=0 dock_ms=0 read_crop_ms=0 verify_ms=0)"
            )
        );

        // 2. If `is_panel` overshoots the outer deadline, report `TimedOut`.
        let clock = Cell::new(t0 + Duration::from_millis(122));
        let err = try_crop_window_with(
            &target,
            false,
            outer,
            || clock.get(),
            &StepTracker::new(),
            false,
            |_| Bounded::Ready(vec![main_display.clone()]),
            |_, _| Bounded::Ready(Some(None)),
            || Some(png.clone()),
            |_| Bounded::Ready(Arc::from([target.clone()])),
            |_, _, _, _| Ok(()),
            |_, _| {
                clock.set(outer);
                Bounded::TimedOut
            },
        )
        .err();
        assert_eq!(err, Some(SkipReason::TimedOut));

        // 3. When less than `PANEL_CHECK_MAX_WAIT` remains on entry, `is_panel`
        //    is clamped to `outer` and timeout reports `TimedOut`.
        let clock = Cell::new(outer - Duration::from_millis(200));
        let seen_deadline = Cell::new(None);
        let err = try_crop_window_with(
            &target,
            false,
            outer,
            || clock.get(),
            &StepTracker::new(),
            false,
            |_| Bounded::Ready(vec![main_display.clone()]),
            |_, _| Bounded::Ready(Some(None)),
            || Some(png.clone()),
            |_| Bounded::Ready(Arc::from([target.clone()])),
            |_, _, _, _| Ok(()),
            |_, d| {
                seen_deadline.set(Some(d));
                Bounded::TimedOut
            },
        )
        .err();
        assert_eq!(seen_deadline.get(), Some(outer));
        assert_eq!(err, Some(SkipReason::TimedOut));

        // 4. Exact boundary `panel_started == outer - PANEL_CHECK_MAX_WAIT`
        //    clamps `panel_deadline == outer` and returns `TimedOut`.
        let clock = Cell::new(outer - PANEL_CHECK_MAX_WAIT);
        let seen_deadline = Cell::new(None);
        let err = try_crop_window_with(
            &target,
            false,
            outer,
            || clock.get(),
            &StepTracker::new(),
            false,
            |_| Bounded::Ready(vec![main_display.clone()]),
            |_, _| Bounded::Ready(Some(None)),
            || Some(png.clone()),
            |_| Bounded::Ready(Arc::from([target.clone()])),
            |_, _, _, _| Ok(()),
            |_, d| {
                seen_deadline.set(Some(d));
                Bounded::TimedOut
            },
        )
        .err();
        assert_eq!(seen_deadline.get(), Some(outer));
        assert_eq!(err, Some(SkipReason::TimedOut));

        // 5. 0 ms fast-fail (stalled panel gate) with remaining outer budget
        //    returns `PanelCheckTimedOut` immediately with `panel_ms == 0`.
        let clock = Cell::new(t0 + Duration::from_millis(122));
        let tracker = StepTracker::new();
        let err = try_crop_window_with(
            &target,
            false,
            outer,
            || clock.get(),
            &tracker,
            false,
            |_| Bounded::Ready(vec![main_display]),
            |_, _| Bounded::Ready(Some(None)),
            || Some(png),
            |_| Bounded::Ready(Arc::from([target.clone()])),
            |_, _, _, _| Ok(()),
            |_, _| Bounded::TimedOut,
        )
        .err();
        assert_eq!(err, Some(SkipReason::PanelCheckTimedOut));
        assert_eq!(tracker.snapshot(clock.get()).panel_ms, 0);
    }

    #[test]
    fn run_try_crop_window_bounds_worker_to_deadline_and_records_in_flight_step() {
        use std::sync::mpsc;

        let gate = Arc::new(SingleFlight::new(Duration::ZERO));
        let target = win(10, 100, (10.0, 20.0, 30.0, 25.0), 0, true, 1.0);

        // Expired deadline and ineligible candidates fail before spawning work.
        let now = Instant::now();
        assert_eq!(
            run_try_crop_window::<u32, _>(
                &gate,
                &target,
                false,
                now - Duration::from_millis(10),
                |_, _, _, _| panic!("expired deadline must not invoke worker"),
            )
            .0
            .err(),
            Some(SkipReason::TimedOut)
        );
        assert_eq!(
            run_try_crop_window::<u32, _>(&gate, &target, false, now, |_, _, _, _| {
                panic!("zero remaining deadline must not invoke worker");
            })
            .0
            .err(),
            Some(SkipReason::TimedOut)
        );
        assert_eq!(
            run_try_crop_window::<u32, _>(
                &gate,
                &target,
                true,
                now + Duration::from_secs(5),
                |_, _, _, _| panic!("off-space candidate must not invoke worker"),
            )
            .0
            .err(),
            Some(SkipReason::OffSpace)
        );

        // A worker blocked inside `winlist` is cut off at the deadline and its
        // snapshot identifies the in-flight step.
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let started = Instant::now();
        let short_outer = started + Duration::from_millis(200);
        let (res, timings) = run_try_crop_window::<u32, _>(
            &gate,
            &target,
            false,
            short_outer,
            move |_, _, _, tracker| {
                tracker.enter(CropStep::Winlist, Instant::now());
                let _ = entered_tx.send(());
                let _ = release_rx.recv_timeout(Duration::from_secs(5));
                tracker.leave(CropStep::Winlist, Instant::now());
                Ok(1)
            },
        );
        let finished = Instant::now();
        assert_eq!(res, Err(SkipReason::TimedOut));
        assert!(
            finished < short_outer + Duration::from_millis(500),
            "worker cutoff overran outer deadline: {:?}",
            finished.saturating_duration_since(started)
        );
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(timings.active, Some(CropStep::Winlist));
        assert!(timings.format_summary().contains("active=winlist"));

        release_tx.send(()).unwrap();
        let wait_end = Instant::now() + Duration::from_secs(2);
        while gate.is_in_flight() && Instant::now() < wait_end {
            std::thread::yield_now();
        }
        assert!(!gate.is_in_flight());
    }

    #[test]
    fn step_timings_emit_on_slow_and_timed_out_attempts_without_changing_json_schema() {
        use std::cell::Cell;

        let target = win(10, 100, (10.0, 20.0, 30.0, 25.0), 0, true, 1.0);
        let main_display = displays::Display {
            id: 1,
            main: true,
            frame: bounds(0.0, 0.0, 100.0, 80.0),
            scale: Some(1.0),
            mirrored: false,
        };
        let png = encode_rgba_png(100, 80, |_, _| [10, 20, 30, 255]);
        let t0 = Instant::now();
        let deadline = t0 + Duration::from_secs(5);
        let clock = Cell::new(t0);
        let advance = |ms: u64| clock.set(clock.get() + Duration::from_millis(ms));
        let tracker = StepTracker::new();

        try_crop_window_with(
            &target,
            false,
            deadline,
            || clock.get(),
            &tracker,
            false,
            |_| {
                advance(11);
                Bounded::Ready(vec![main_display.clone()])
            },
            |_, _| {
                advance(22);
                Bounded::Ready(Some(None))
            },
            || {
                advance(66);
                Some(png.clone())
            },
            |_| {
                advance(400);
                Bounded::Ready(Arc::from([target.clone()]))
            },
            |_, _, _, _| {
                advance(55);
                Ok(())
            },
            |_, _| {
                advance(33);
                Bounded::Ready(false)
            },
        )
        .expect("crop succeeds");

        let timings = tracker.snapshot(clock.get());
        assert_eq!(timings.displays_ms, 11);
        assert_eq!(timings.parent_ms, 22);
        assert_eq!(timings.panel_ms, 33);
        assert_eq!(timings.winlist_ms, 400);
        assert_eq!(timings.dock_ms, 55);
        assert_eq!(timings.read_crop_ms, 66);
        // Post-crop confirmation reuses the window-list snapshot: no IPC.
        assert_eq!(timings.verify_ms, 0);
        assert_eq!(timings.active, None);

        // Fast Ok (<= 500 ms) omits `detail` completely.
        let fast_ok = serde_json::to_value(ok_attempt(500, &timings)).unwrap();
        let fast_ok_obj = fast_ok.as_object().unwrap();
        assert_eq!(fast_ok_obj.len(), 3);
        assert_eq!(fast_ok["backend"], "shared_display");
        assert_eq!(fast_ok["ms"], 500);
        assert_eq!(fast_ok["outcome"], "ok");
        assert!(!fast_ok_obj.contains_key("detail"));

        // Slow Ok (> 500 ms) emits concise per-step timing inside `detail` without
        // adding extra JSON keys beyond the standard `ShotAttempt` schema.
        let slow_ok = serde_json::to_value(ok_attempt(501, &timings)).unwrap();
        let slow_ok_obj = slow_ok.as_object().unwrap();
        assert_eq!(slow_ok_obj.len(), 4);
        assert_eq!(slow_ok["outcome"], "ok");
        assert_eq!(
            slow_ok["detail"],
            "displays_ms=11 parent_ms=22 panel_ms=33 winlist_ms=400 dock_ms=55 read_crop_ms=66 verify_ms=0"
        );

        // Fast non-timeout skip keeps plain reason text; slow skip and any
        // timeout append the timing breakdown.
        let fast_skip = skip_attempt_with_timings(
            SkipReason::Occluded(OcclusionReason::Window { layer: 0 }),
            500,
            Some(&timings),
        );
        assert_eq!(fast_skip.detail.as_deref(), Some("occluded: layer 0"));

        let slow_skip = skip_attempt_with_timings(SkipReason::Stale, 664, Some(&timings));
        assert_eq!(
            slow_skip.detail.as_deref(),
            Some(
                "stale (displays_ms=11 parent_ms=22 panel_ms=33 winlist_ms=400 dock_ms=55 read_crop_ms=66 verify_ms=0)"
            )
        );

        let timed_out_json = serde_json::to_value(skip_attempt_with_timings(
            SkipReason::TimedOut,
            40,
            Some(&timings),
        ))
        .unwrap();
        assert_eq!(timed_out_json.as_object().unwrap().len(), 4);
        assert_eq!(timed_out_json["outcome"], "skipped_budget");
        assert_eq!(
            timed_out_json["detail"],
            "timed_out (displays_ms=11 parent_ms=22 panel_ms=33 winlist_ms=400 dock_ms=55 read_crop_ms=66 verify_ms=0)"
        );
    }

    #[test]
    fn run_bounded_crop_cuts_off_stalled_leader_and_recovers_once_released() {
        use std::sync::mpsc;
        const P: Duration = WEDGED_WORKER_AFTER;

        let gate = Arc::new(SingleFlight::new(Duration::ZERO));

        // Already-expired deadline returns TimedOut without spawning work.
        assert_eq!(
            run_bounded_crop::<u32, _>(&gate, Instant::now() - Duration::from_millis(1), P, |_| {
                panic!("expired deadline must not invoke work");
            })
            .err(),
            Some(SkipReason::TimedOut)
        );

        // Stalled leader returns TimedOut at deadline and sets `gave_up`.
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let saw_gave_up = Arc::new(AtomicBool::new(false));
        let saw_flag = Arc::clone(&saw_gave_up);
        let started = Instant::now();
        let first = run_bounded_crop(
            &gate,
            started + Duration::from_millis(25),
            P,
            move |gave_up| {
                entered_tx.send(()).unwrap();
                let _ = release_rx.recv_timeout(Duration::from_secs(5));
                saw_flag.store(gave_up.load(Ordering::Acquire), Ordering::Release);
                Ok::<u32, SkipReason>(1)
            },
        );
        assert_eq!(first, Err(SkipReason::TimedOut));
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "stalled leader must not hold caller past deadline"
        );
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        // A caller arriving while that worker is recently stalled queues for
        // its turn (WindowServer is slow, not wedged). If the worker is still
        // blocked when the caller's own deadline passes, that is a timeout,
        // which ends the capture without native fallback.
        let second_started = Instant::now();
        let second = run_bounded_crop::<u32, _>(
            &gate,
            second_started + Duration::from_millis(100),
            P,
            |_| panic!("stalled gate must not start a second worker"),
        );
        assert_eq!(second, Err(SkipReason::TimedOut));
        assert!(second_started.elapsed() >= Duration::from_millis(100));
        assert!(second_started.elapsed() < Duration::from_secs(1));

        // Once the stall is older than the patience, the worker is wedged:
        // refused at once with WorkerStalled, which hands off to native.
        std::thread::sleep(Duration::from_millis(30));
        let wedged_started = Instant::now();
        let wedged = run_bounded_crop::<u32, _>(
            &gate,
            wedged_started + Duration::from_secs(5),
            Duration::from_millis(10),
            |_| panic!("wedged gate must not start a second worker"),
        );
        assert_eq!(wedged, Err(SkipReason::WorkerStalled));
        assert!(wedged_started.elapsed() < Duration::from_secs(1));

        // A queued caller runs as soon as the stalled worker returns, and the
        // worker saw that its caller gave up.
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            release_tx.send(()).unwrap();
        });
        let third = run_bounded_crop(&gate, Instant::now() + Duration::from_secs(2), P, |_| {
            Ok::<u32, SkipReason>(42)
        });
        assert_eq!(third, Ok(42));
        releaser.join().unwrap();
        assert!(saw_gave_up.load(Ordering::Acquire));
        assert!(!gate.is_in_flight());

        // Panicking worker maps to WorkerFailed and reopens the gate.
        let panicked =
            run_bounded_crop::<u32, _>(&gate, Instant::now() + Duration::from_secs(2), P, |_| {
                panic!("simulated worker panic");
            });
        assert_eq!(panicked, Err(SkipReason::WorkerFailed));
        assert!(!gate.is_in_flight());
    }

    #[test]
    fn occlusion_check_defers_dock_and_indicator_lookups_past_definitive_occluders() {
        const DOCK_PID: i32 = 501;
        let display = bounds(0.0, 0.0, 1600.0, 1200.0);
        let dock = named_win(
            7,
            DOCK_PID,
            "Dock",
            "Dock",
            (0.0, 0.0, 1600.0, 1200.0),
            DOCK_WINDOW_LAYER,
        );
        let target = win(10, 100, (100.0, 100.0, 400.0, 300.0), 0, true, 1.0);
        let pill = named_win(11, 100, "App10", "Window", (116.0, 116.0, 66.0, 20.0), 0);
        let occluder = named_win(
            12,
            200,
            "System Settings",
            "General",
            (150.0, 150.0, 300.0, 200.0),
            0,
        );

        // Layer-20 Dock and same-PID indicator pill sit ahead of a layer-0
        // cross-PID occluder; Pass 1 must fail closed immediately without
        // invoking `is_dock_pid`, `visible_frame`, `window_parent`, or indicators.
        assert_eq!(
            check_unoccluded_bounded(
                &target,
                &display,
                &[dock.clone(), pill.clone(), occluder, target.clone()],
                true,
                |_| panic!("is_dock_pid must not run when a definitive occluder exists"),
                |_| panic!("visible_frame must not run when a definitive occluder exists"),
                |_| panic!("window_parent must not run when a definitive occluder exists"),
                |_| panic!("indicators_in must not run when a definitive occluder exists"),
                || panic!("all_indicators must not run when a definitive occluder exists"),
            ),
            Err(SkipReason::Occluded(OcclusionReason::Window { layer: 0 }))
        );

        // Missing or wrong-PID target behind Dock / indicator fails as Stale
        // without running deferred probes.
        let wrong_pid = win(10, 999, (100.0, 100.0, 400.0, 300.0), 0, true, 1.0);
        for list in [
            vec![dock.clone(), pill.clone()],
            vec![dock.clone(), pill.clone(), wrong_pid],
        ] {
            assert_eq!(
                check_unoccluded_bounded(
                    &target,
                    &display,
                    &list,
                    true,
                    |_| panic!("is_dock_pid must not run when target is missing or stale"),
                    |_| panic!("visible_frame must not run when target is missing or stale"),
                    |_| panic!("window_parent must not run when target is missing or stale"),
                    |_| panic!("indicators_in must not run when target is missing or stale"),
                    || panic!("all_indicators must not run when target is missing or stale"),
                ),
                Err(SkipReason::Stale)
            );
        }

        // Without a definitive occluder, a spoofed Dock backing window still
        // runs `is_dock_pid` and fails closed at layer 20 without reading
        // `visible_frame` or `window_parent`.
        let spoofed_dock = named_win(
            13,
            999,
            "Dock",
            "Dock",
            (0.0, 0.0, 1600.0, 1200.0),
            DOCK_WINDOW_LAYER,
        );
        assert_eq!(
            check_unoccluded_bounded(
                &target,
                &display,
                &[spoofed_dock, pill, target.clone()],
                true,
                |pid| pid == DOCK_PID,
                |_| panic!("visible_frame must not run for spoofed Dock PID"),
                |_| panic!("window_parent must not run after spoofed Dock fails"),
                |_| panic!("indicators_in must not run after spoofed Dock fails"),
                || panic!("all_indicators must not run after spoofed Dock fails"),
            ),
            Err(SkipReason::Occluded(OcclusionReason::Window {
                layer: DOCK_WINDOW_LAYER
            }))
        );
    }

    fn frame_info(
        display: (f64, f64, f64, f64, u32, u32, f64),
        windows: Option<Vec<cua_driver_core::display_frame_info::FrameWindow>>,
        windows_truncated: bool,
    ) -> DisplayFrameInfo {
        let (x, y, width, height, pixel_width, pixel_height, scale) = display;
        DisplayFrameInfo {
            display: cua_driver_core::display_frame_info::FrameDisplay {
                id: 1,
                x,
                y,
                width,
                height,
                pixel_width,
                pixel_height,
                scale,
            },
            windows,
            windows_truncated,
        }
    }

    fn listed(
        window_id: u32,
        pid: i32,
        (x, y, width, height): (f64, f64, f64, f64),
        layer: i32,
        alpha: Option<f64>,
    ) -> cua_driver_core::display_frame_info::FrameWindow {
        cua_driver_core::display_frame_info::FrameWindow {
            window_id,
            pid,
            layer,
            x,
            y,
            width,
            height,
            alpha,
        }
    }

    const MAIN_2X: (f64, f64, f64, f64, u32, u32, f64) = (0.0, 0.0, 100.0, 80.0, 200, 160, 2.0);

    #[test]
    fn caller_metadata_converts_display_geometry_and_window_list() {
        let seen = win(10, 100, (10.0, 20.0, 30.0, 25.0), 0, true, 0.75);
        let info = frame_info(
            MAIN_2X,
            Some(vec![
                listed(5, 200, (60.0, 0.0, 20.0, 20.0), 0, None),
                listed(10, 100, (10.0, 20.0, 30.0, 25.0), 0, None),
                listed(3, 300, (0.0, 0.0, 100.0, 80.0), -2147483624, Some(0.0)),
            ]),
            false,
        );
        let metadata = caller_metadata(&info, &seen).expect("main display metadata converts");
        assert_eq!(
            metadata.display,
            displays::Display {
                id: 1,
                main: true,
                frame: bounds(0.0, 0.0, 100.0, 80.0),
                scale: Some(2.0),
                mirrored: false,
            }
        );
        assert_eq!(metadata.pixels, (200, 160));
        let windows = metadata.windows.expect("list reaches the target");
        assert_eq!(
            windows.iter().map(|w| w.window_id).collect::<Vec<_>>(),
            [5, 10, 3],
            "front-to-back order is kept"
        );
        assert_eq!(
            windows[0],
            WindowDescription {
                window_id: 5,
                pid: 200,
                app_name: String::new(),
                title: String::new(),
                bounds: bounds(60.0, 0.0, 20.0, 20.0),
                layer: 0,
                is_on_screen: true,
                alpha: 1.0,
            },
            "unknown alpha counts as opaque"
        );
        assert_eq!(
            windows[1], seen,
            "target keeps the names and alpha read for `seen`"
        );
        assert_eq!(windows[2].alpha, 0.0);
    }

    #[test]
    fn caller_metadata_ignores_other_displays_and_lists_that_miss_the_target() {
        let seen = win(10, 100, (10.0, 20.0, 30.0, 25.0), 0, true, 1.0);
        let target = listed(10, 100, (10.0, 20.0, 30.0, 25.0), 0, Some(1.0));
        let other = listed(5, 200, (60.0, 0.0, 20.0, 20.0), 0, Some(1.0));

        // Only the main display has a (0, 0) origin.
        for origin in [(-100.0, 0.0), (0.0, 80.0), (1280.0, 0.0)] {
            let display = (origin.0, origin.1, 100.0, 80.0, 200, 160, 2.0);
            let info = frame_info(display, Some(vec![target.clone()]), false);
            assert_eq!(caller_metadata(&info, &seen), None, "{origin:?}");
        }

        // A truncated list still proves occlusion when it reaches the target:
        // everything in front of it is listed.
        let truncated = frame_info(MAIN_2X, Some(vec![other.clone(), target.clone()]), true);
        assert_eq!(
            caller_metadata(&truncated, &seen)
                .unwrap()
                .windows
                .unwrap()
                .len(),
            2
        );

        // Without the target (truncated or not) or without a list, the
        // display is still used but the snapshot comes from WindowServer.
        for info in [
            frame_info(MAIN_2X, Some(vec![other.clone()]), true),
            frame_info(MAIN_2X, Some(vec![other.clone()]), false),
            frame_info(MAIN_2X, Some(vec![]), false),
            frame_info(MAIN_2X, None, false),
        ] {
            let metadata = caller_metadata(&info, &seen).expect("display still converts");
            assert_eq!(metadata.windows, None, "{info:?}");
            assert_eq!(metadata.display.frame, bounds(0.0, 0.0, 100.0, 80.0));
        }
    }

    #[test]
    fn crop_sources_answer_from_metadata_and_fall_back_per_lookup() {
        use std::cell::Cell;
        let seen = win(10, 100, (10.0, 20.0, 30.0, 25.0), 0, true, 1.0);
        let deadline = Instant::now() + Duration::from_secs(5);

        // Full metadata: neither live lookup runs.
        let full = frame_info(
            MAIN_2X,
            Some(vec![listed(10, 100, (10.0, 20.0, 30.0, 25.0), 0, None)]),
            false,
        );
        let metadata = caller_metadata(&full, &seen).unwrap();
        let sources = crop_sources(
            Some(metadata.clone()),
            |_| panic!("display list must come from display_frame_info"),
            |_| panic!("window list must come from display_frame_info"),
        );
        assert!(!sources.names_listed);
        let Bounded::Ready(displays) = (sources.displays)(deadline) else {
            panic!("metadata answers at once");
        };
        assert_eq!(displays, vec![metadata.display.clone()]);
        let Bounded::Ready(windows) = (sources.on_screen)(deadline) else {
            panic!("metadata answers at once");
        };
        assert!(Arc::ptr_eq(&windows, metadata.windows.as_ref().unwrap()));

        // Display only (no list, or a list that misses the target): the
        // occlusion snapshot comes from WindowServer, names included.
        let live_scans = Cell::new(0);
        let display_only = caller_metadata(&frame_info(MAIN_2X, None, true), &seen).unwrap();
        let sources = crop_sources(
            Some(display_only),
            |_| panic!("display must come from display_frame_info"),
            |_| {
                live_scans.set(live_scans.get() + 1);
                Bounded::Ready(Arc::from([seen.clone()]))
            },
        );
        assert!(sources.names_listed);
        assert!(matches!((sources.displays)(deadline), Bounded::Ready(_)));
        assert!(matches!((sources.on_screen)(deadline), Bounded::Ready(_)));
        assert_eq!(live_scans.get(), 1);

        // No metadata: both lookups are live, exactly as before.
        let live_displays = Cell::new(0);
        let sources = crop_sources(
            None,
            |_| {
                live_displays.set(live_displays.get() + 1);
                Bounded::TimedOut
            },
            |_| {
                live_scans.set(live_scans.get() + 1);
                Bounded::TimedOut
            },
        );
        assert!(sources.names_listed);
        assert!(matches!((sources.displays)(deadline), Bounded::TimedOut));
        assert!(matches!((sources.on_screen)(deadline), Bounded::TimedOut));
        assert_eq!((live_displays.get(), live_scans.get()), (1, 2));
    }

    #[test]
    fn caller_metadata_crop_matches_the_live_path_pixel_for_pixel() {
        // A 2x staged frame whose every pixel encodes its own position.
        let png = encode_rgba_png(200, 160, |x, y| [x as u8, y as u8, (x ^ y) as u8, 255]);
        let deadline = Instant::now() + Duration::from_secs(5);
        let cases = [
            win(10, 100, (10.0, 20.0, 30.0, 25.0), 0, true, 1.0),
            win(10, 100, (0.0, 0.0, 100.0, 80.0), 0, true, 1.0),
            win(10, 100, (10.5, 20.5, 30.0, 25.5), 0, true, 1.0),
            win(10, 100, (70.0, 55.0, 30.0, 25.0), 0, true, 1.0),
        ];
        let behind = win(7, 300, (0.0, 0.0, 100.0, 80.0), 0, true, 1.0);
        // In front of every target but fully transparent, so never covering.
        let beside = win(5, 200, (0.0, 0.0, 5.0, 5.0), 0, true, 0.0);
        let live_display = displays::Display {
            id: 1,
            main: true,
            frame: bounds(0.0, 0.0, 100.0, 80.0),
            scale: Some(2.0),
            mirrored: false,
        };
        let as_listed = |w: &WindowDescription| {
            let b = &w.bounds;
            listed(
                w.window_id,
                w.pid,
                (b.x, b.y, b.width, b.height),
                w.layer,
                Some(w.alpha),
            )
        };
        for seen in cases {
            let live_list: Arc<[WindowDescription]> =
                Arc::from([beside.clone(), seen.clone(), behind.clone()]);
            let check = |names_listed: bool| {
                move |target: &WindowDescription,
                      display_frame: &WindowBounds,
                      front_to_back: &[WindowDescription],
                      _: Instant| {
                    check_unoccluded_bounded(
                        target,
                        display_frame,
                        front_to_back,
                        names_listed,
                        |_| false,
                        |_| panic!("no Dock window in this list"),
                        |_| panic!("no indicator candidate in this list"),
                        |_| HashSet::new(),
                        || panic!("no indicator candidate in this list"),
                    )
                }
            };

            let (live_raw, live_now) = try_crop_window_with(
                &seen,
                false,
                deadline,
                Instant::now,
                &StepTracker::new(),
                false,
                |_| Bounded::Ready(vec![live_display.clone()]),
                |_, _| Bounded::Ready(Some(None)),
                || Some(png.clone()),
                |_| Bounded::Ready(Arc::clone(&live_list)),
                check(true),
                |_, _| Bounded::Ready(false),
            )
            .expect("live crop succeeds");

            let info = frame_info(
                MAIN_2X,
                Some(live_list.iter().map(as_listed).collect()),
                false,
            );
            let sources = crop_sources(
                caller_metadata(&info, &seen),
                |_| panic!("live display lookup must not run"),
                |_| panic!("live window scan must not run"),
            );
            let (fast_raw, fast_now) = try_crop_window_with(
                &seen,
                false,
                deadline,
                Instant::now,
                &StepTracker::new(),
                sources.verify_before_crop,
                sources.displays,
                |_, _| Bounded::Ready(Some(None)),
                || Some(png.clone()),
                sources.on_screen,
                check(sources.names_listed),
                |_, _| Bounded::Ready(false),
            )
            .expect("metadata crop succeeds");

            assert_eq!(fast_raw.native, live_raw.native, "{seen:?}");
            assert_eq!(fast_raw.image, live_raw.image, "{seen:?}");
            assert_eq!(fast_now, live_now, "{seen:?}");
            let b = &seen.bounds;
            let origin = ((b.x * 2.0).round() as u8, (b.y * 2.0).round() as u8);
            assert_eq!(&fast_raw.image.pixels[..2], &[origin.0, origin.1]);
        }
    }

    #[test]
    fn caller_window_list_still_refuses_stale_and_covered_targets() {
        let png = encode_rgba_png(200, 160, |_, _| [10, 20, 30, 255]);
        let deadline = Instant::now() + Duration::from_secs(5);
        let seen = win(10, 100, (10.0, 20.0, 30.0, 25.0), 0, true, 1.0);
        let run = |windows: Vec<cua_driver_core::display_frame_info::FrameWindow>,
                   truncated: bool| {
            let sources = crop_sources(
                caller_metadata(&frame_info(MAIN_2X, Some(windows), truncated), &seen),
                |_| panic!("live display lookup must not run"),
                |_| Bounded::Ready(Arc::from([seen.clone()])),
            );
            let names_listed = sources.names_listed;
            try_crop_window_with(
                &seen,
                false,
                deadline,
                Instant::now,
                &StepTracker::new(),
                sources.verify_before_crop,
                sources.displays,
                |_, _| Bounded::Ready(Some(None)),
                || Some(png.clone()),
                sources.on_screen,
                |target, display_frame, front_to_back, _| {
                    check_unoccluded_bounded(
                        target,
                        display_frame,
                        front_to_back,
                        names_listed,
                        |_| false,
                        |_| panic!("no Dock window here"),
                        |_| Bounded::Ready(None),
                        |_| HashSet::new(),
                        || Bounded::Ready(HashSet::new()),
                    )
                },
                |_, _| Bounded::Ready(false),
            )
            .map(|(_, now)| now)
        };
        let target = listed(10, 100, (10.0, 20.0, 30.0, 25.0), 0, Some(1.0));

        // Covered in the caller's list, even when the list is truncated.
        for truncated in [false, true] {
            let cover = listed(5, 200, (20.0, 25.0, 10.0, 10.0), 0, None);
            assert_eq!(
                run(vec![cover, target.clone()], truncated),
                Err(SkipReason::Occluded(OcclusionReason::Window { layer: 0 }))
            );
        }
        // Moved, resized or re-owned between the frame and `seen`: stale.
        for drifted in [
            listed(10, 100, (12.0, 20.0, 30.0, 25.0), 0, Some(1.0)),
            listed(10, 100, (10.0, 20.0, 31.0, 25.0), 0, Some(1.0)),
            listed(10, 101, (10.0, 20.0, 30.0, 25.0), 0, Some(1.0)),
            listed(10, 100, (10.0, 20.0, 30.0, 25.0), 3, Some(1.0)),
        ] {
            assert_eq!(run(vec![drifted], false), Err(SkipReason::Stale));
        }
        // Transparent in the caller's list.
        assert_eq!(
            run(
                vec![listed(10, 100, (10.0, 20.0, 30.0, 25.0), 0, Some(0.0))],
                false
            ),
            Err(SkipReason::Transparent)
        );
        // Truncated before the target: the live snapshot (unoccluded) decides.
        let far = listed(5, 200, (90.0, 70.0, 5.0, 5.0), 0, None);
        assert_eq!(run(vec![far.clone()], true), Ok(seen.clone()));
        // Behind-the-target windows never matter.
        let behind = listed(7, 300, (0.0, 0.0, 100.0, 80.0), 0, None);
        assert_eq!(run(vec![far, target, behind], true), Ok(seen.clone()));
    }

    #[test]
    fn caller_window_list_refuses_occluded_and_stale_targets_before_parent_and_png_decode() {
        let deadline = Instant::now() + Duration::from_secs(5);
        let seen = win(10, 100, (10.0, 20.0, 30.0, 25.0), 0, true, 1.0);
        let target = listed(10, 100, (10.0, 20.0, 30.0, 25.0), 0, Some(1.0));
        let cover = listed(5, 200, (20.0, 25.0, 10.0, 10.0), 0, None);
        let moved = listed(10, 100, (12.0, 20.0, 30.0, 25.0), 0, Some(1.0));

        for (windows, expected) in [
            (
                vec![cover, target],
                SkipReason::Occluded(OcclusionReason::Window { layer: 0 }),
            ),
            (vec![moved], SkipReason::Stale),
        ] {
            let sources = crop_sources(
                caller_metadata(&frame_info(MAIN_2X, Some(windows), false), &seen),
                |_| panic!("live display lookup must not run"),
                |_| panic!("live window scan must not run"),
            );
            assert!(sources.verify_before_crop);
            let names_listed = sources.names_listed;
            let err = try_crop_window_with(
                &seen,
                false,
                deadline,
                Instant::now,
                &StepTracker::new(),
                sources.verify_before_crop,
                sources.displays,
                |_, _| panic!("parent lookup must not run when caller window list refuses target"),
                || panic!("PNG read/decode must not run when caller window list refuses target"),
                sources.on_screen,
                |target, display_frame, front_to_back, _| {
                    check_unoccluded_bounded(
                        target,
                        display_frame,
                        front_to_back,
                        names_listed,
                        |_| false,
                        |_| panic!("no Dock window here"),
                        |_| Bounded::Ready(None),
                        |_| HashSet::new(),
                        || Bounded::Ready(HashSet::new()),
                    )
                },
                |_, _| panic!("panel check must not run when caller window list refuses target"),
            )
            .err();
            assert_eq!(err, Some(expected));
        }
    }

    #[test]
    fn unnamed_dock_backing_window_is_accepted_only_from_caller_lists() {
        const DOCK_PID: i32 = 501;
        let display = bounds(0.0, 0.0, 100.0, 80.0);
        let target = win(10, 100, (10.0, 10.0, 30.0, 25.0), 0, true, 1.0);
        let unnamed_dock = WindowDescription {
            app_name: String::new(),
            title: String::new(),
            ..win(
                3,
                DOCK_PID,
                (0.0, 0.0, 100.0, 80.0),
                DOCK_WINDOW_LAYER,
                true,
                1.0,
            )
        };
        let list = [unnamed_dock.clone(), target.clone()];
        let check = |names_listed: bool, dock_pid: i32, usable: WindowBounds| {
            check_unoccluded_bounded(
                &target,
                &display,
                &list,
                names_listed,
                |pid| pid == dock_pid,
                |_| Bounded::Ready(Some(usable.clone())),
                |_| Bounded::Ready(None),
                |_| HashSet::new(),
                || Bounded::Ready(HashSet::new()),
            )
        };
        let visible = bounds(0.0, 0.0, 100.0, 70.0);
        // Caller list: no names to compare, so layer, frame, Dock executable
        // and visibleFrame decide.
        assert_eq!(check(false, DOCK_PID, visible.clone()), Ok(()));
        assert_eq!(
            check(false, DOCK_PID, bounds(0.0, 0.0, 100.0, 30.0)),
            Err(SkipReason::Occluded(OcclusionReason::DockStrip))
        );
        assert_eq!(
            check(false, 999, visible.clone()),
            Err(SkipReason::Occluded(OcclusionReason::Window {
                layer: DOCK_WINDOW_LAYER
            })),
            "a non-Dock process is still an occluder"
        );
        // Live list: names are still required, exactly as before.
        assert_eq!(
            check(true, DOCK_PID, visible),
            Err(SkipReason::Occluded(OcclusionReason::Window {
                layer: DOCK_WINDOW_LAYER
            }))
        );
    }

    #[test]
    fn png_dimensions_reads_the_header_only() {
        let png = encode_rgba_png(200, 160, |_, _| [0, 0, 0, 255]);
        assert_eq!(png_dimensions(&png), Some((200, 160)));
        assert_eq!(png_dimensions(&png[..20]), None);
        assert_eq!(png_dimensions(b"not a png at all, not even close"), None);
        let mut wrong_chunk = png.clone();
        wrong_chunk[12..16].copy_from_slice(b"IDAT");
        assert_eq!(png_dimensions(&wrong_chunk), None);
    }

    #[test]
    fn panel_step_uses_request_classification_without_live_probe() {
        use crate::windows::{PanelCheckSource, PanelPrewarmOutcome, TestPanelServiceGate};

        const SERVICE_PID: i32 = 20;
        let t0 = Instant::now();
        let clock = Arc::new(Mutex::new(t0 + Duration::from_millis(1)));
        let gate = TestPanelServiceGate::with_clock(Arc::clone(&clock));
        let target = win(10, 100, (10.0, 20.0, 30.0, 25.0), 0, true, 1.0);
        let main_display = displays::Display {
            id: 1,
            main: true,
            frame: bounds(0.0, 0.0, 100.0, 80.0),
            scale: Some(1.0),
            mirrored: false,
        };
        let png = encode_rgba_png(100, 80, |_, _| [10, 20, 30, 255]);

        // Prewarm starts after `seen_at = t0` and finishes at t0 + 300 ms.
        let clock_bg = Arc::clone(&clock);
        assert_eq!(
            gate.prewarm_classification(&target, t0, SERVICE_PID, move |_| {
                *clock_bg.lock().unwrap() = t0 + Duration::from_millis(300);
                Some(Vec::new())
            }),
            PanelPrewarmOutcome::Started
        );
        let wait_end = Instant::now() + Duration::from_secs(2);
        while gate.has_active_flight() && Instant::now() < wait_end {
            std::thread::yield_now();
        }
        assert!(!gate.has_active_flight());

        // Occlusion / dock work completes past the 250 ms TTL (at t0 + 430 ms).
        *clock.lock().unwrap() = t0 + Duration::from_millis(430);
        let outer = t0 + Duration::from_secs(5);
        let tracker = StepTracker::new();
        let clock_crop = Arc::clone(&clock);
        let (raw, confirmed) = try_crop_window_with_panel_meta(
            &target,
            false,
            outer,
            move || *clock_crop.lock().unwrap(),
            &tracker,
            false,
            |_| Bounded::Ready(vec![main_display]),
            |_, _| Bounded::Ready(Some(None)),
            || Some(png),
            |_| Bounded::Ready(Arc::from([target.clone()])),
            |_, _, _, _| Ok(()),
            |window, d| {
                let outcome =
                    gate.is_open_save_panel_for_request(window, t0, SERVICE_PID, Some(d), |_| {
                        panic!("panel step must reuse request classification without a live probe")
                    });
                let is_panel = match outcome.is_panel {
                    Bounded::Ready(Ok(val)) => Bounded::Ready(val),
                    Bounded::Ready(Err(GaveUp)) | Bounded::TimedOut => Bounded::TimedOut,
                };
                (is_panel, Some(outcome.meta))
            },
        )
        .expect("crop succeeds using prewarmed request classification");
        assert_eq!(raw.native, (30, 25));
        assert_eq!(confirmed, target);

        let timings = tracker.snapshot(*clock.lock().unwrap());
        assert_eq!(
            timings.panel.map(|m| m.source),
            Some(PanelCheckSource::Request)
        );
        let detail = ok_attempt(600, &timings)
            .detail
            .expect("slow ok emits step timings");
        assert!(
            detail.contains("panel_src=request panel_services=1 fence_miss=0 probe_ms=0"),
            "unexpected detail: {detail}"
        );
    }

    #[test]
    fn panel_timeout_detail_reports_source() {
        use crate::windows::{PanelCheckSource, TestPanelServiceGate};
        use std::sync::mpsc;

        const SERVICE_PID: i32 = 20;
        let target = win(10, 100, (10.0, 20.0, 30.0, 25.0), 0, true, 1.0);
        let main_display = displays::Display {
            id: 1,
            main: true,
            frame: bounds(0.0, 0.0, 100.0, 80.0),
            scale: Some(1.0),
            mirrored: false,
        };
        let png = encode_rgba_png(100, 80, |_, _| [10, 20, 30, 255]);

        // 1. Live probe timeout records panel_src=probe (and fence_miss=0 on cold miss).
        let t0 = Instant::now();
        let clock = Arc::new(Mutex::new(t0 + Duration::from_millis(1)));
        let gate = TestPanelServiceGate::with_clock(Arc::clone(&clock));
        let tracker = StepTracker::new();
        let outer = t0 + Duration::from_secs(5);
        let clock_crop = Arc::clone(&clock);
        let err = try_crop_window_with_panel_meta(
            &target,
            false,
            outer,
            move || *clock_crop.lock().unwrap(),
            &tracker,
            false,
            |_| Bounded::Ready(vec![main_display.clone()]),
            |_, _| Bounded::Ready(Some(None)),
            || Some(png.clone()),
            |_| Bounded::Ready(Arc::from([target.clone()])),
            |_, _, _, _| Ok(()),
            |window, _d| {
                // Use an already-expired wall deadline so the gate times out immediately
                // on the probe path without blocking the test.
                let expired = Instant::now() - Duration::from_millis(1);
                let outcome = gate.is_open_save_panel_for_request(
                    window,
                    t0,
                    SERVICE_PID,
                    Some(expired),
                    |_| None,
                );
                let is_panel = match outcome.is_panel {
                    Bounded::Ready(Ok(val)) => Bounded::Ready(val),
                    Bounded::Ready(Err(GaveUp)) | Bounded::TimedOut => Bounded::TimedOut,
                };
                (is_panel, Some(outcome.meta))
            },
        )
        .err();
        assert_eq!(err, Some(SkipReason::PanelCheckTimedOut));
        let timings = tracker.snapshot(*clock.lock().unwrap());
        let attempt =
            skip_attempt_with_timings(SkipReason::PanelCheckTimedOut, 100, Some(&timings));
        let detail = attempt.detail.as_deref().expect("timeout emits detail");
        assert!(detail.starts_with("panel_check_timed_out ("), "{detail}");
        assert!(
            detail.contains("panel_src=probe panel_services=1 fence_miss=0 probe_ms="),
            "unexpected probe timeout detail: {detail}"
        );

        // 2. Timeout while joined to an in-flight prewarm reports panel_src=joined.
        let joined_gate = TestPanelServiceGate::new();
        let seen_joined = Instant::now();
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        assert!(joined_gate.try_start_prewarm(SERVICE_PID, move |_| {
            let _ = entered_tx.send(());
            let _ = release_rx.recv();
            Some(Vec::new())
        }));
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        let tracker = StepTracker::new();
        let outer = Instant::now() + Duration::from_secs(5);
        let err = try_crop_window_with_panel_meta(
            &target,
            false,
            outer,
            Instant::now,
            &tracker,
            false,
            |_| Bounded::Ready(vec![main_display]),
            |_, _| Bounded::Ready(Some(None)),
            || Some(png),
            |_| Bounded::Ready(Arc::from([target.clone()])),
            |_, _, _, _| Ok(()),
            |window, _d| {
                let short = Instant::now() + Duration::from_millis(15);
                let outcome = joined_gate.is_open_save_panel_for_request(
                    window,
                    seen_joined,
                    SERVICE_PID,
                    Some(short),
                    |_| panic!("must join active prewarm instead of starting a new probe"),
                );
                assert_eq!(outcome.meta.source, PanelCheckSource::Joined);
                let is_panel = match outcome.is_panel {
                    Bounded::Ready(Ok(val)) => Bounded::Ready(val),
                    Bounded::Ready(Err(GaveUp)) | Bounded::TimedOut => Bounded::TimedOut,
                };
                (is_panel, Some(outcome.meta))
            },
        )
        .err();
        drop(release_tx);
        let wait_end = Instant::now() + Duration::from_secs(2);
        while joined_gate.has_active_flight() && Instant::now() < wait_end {
            std::thread::yield_now();
        }
        assert_eq!(err, Some(SkipReason::PanelCheckTimedOut));
        let timings = tracker.snapshot(Instant::now());
        let attempt = skip_attempt_with_timings(SkipReason::PanelCheckTimedOut, 15, Some(&timings));
        let detail = attempt.detail.as_deref().expect("timeout emits detail");
        assert!(
            detail.contains("panel_src=joined panel_services=1 fence_miss=0 probe_ms="),
            "unexpected joined timeout detail: {detail}"
        );
    }
}
