// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Pictures of windows and displays.
//!
//! ScreenCaptureKit ([`sck`]) captures first. It returns nothing for a window
//! on a Space the user is not looking at. The private SkyLight call
//! `SLSHWCaptureWindowList` reads such a window's backing store without
//! switching Spaces, ordering windows or activating anything, so there it
//! comes first. `screencapture` ([`tool`]) is a separate process, and helps
//! only where ScreenCaptureKit answered with an error.

mod coalesce;
pub(crate) mod displays;
mod frame_status;
pub mod live;
mod menu_bar;
mod parent;
mod pixels;
mod sck;
mod shared_display;
mod shared_window;
mod tool;
pub(crate) mod visibility;

pub(crate) use displays::invalidate_active_display_cache;
pub(crate) use frame_status::frame_status;
#[cfg(test)]
pub(crate) use parent::{has_cached_window_parent_for_test, seed_window_parent_for_test};
pub(crate) use parent::{invalidate_window_parent, invalidate_window_parent_cache};
pub(crate) use shared_display::invalidate_visible_frame_cache;

/// Asynchronously pre-warm the cached primary display `visibleFrame` on the
/// main dispatch queue so the first staged display-frame crop does not pay a
/// cold AppKit hop.
///
/// Safe to call from any thread and a no-op without graphic access. Runs inline
/// when called on OS thread 0. When called off thread 0, this function enqueues
/// work directly onto `_dispatch_main_q` without blocking or tripping the
/// main-queue stall breaker, so callers must only invoke it in processes whose
/// main thread actively drains (or is about to drain) `_dispatch_main_q` (for
/// example `cua-driver serve` via AppKit `[NSApp run]` or
/// [`crate::run_main_runloop`]). Calling it off the main thread in a process
/// that never pumps `_dispatch_main_q` leaves the closure queued until exit
/// without populating the cache. It does not start an AppKit event loop; under
/// a bare `CFRunLoopRun` the cached entry uses the 5 s fallback TTL.
pub fn prewarm_visible_frame() {
    shared_display::prewarm_visible_frame();
}

use crate::{
    ax::exact_target::{GATE_PHASE_PANEL_SERVICE, GATE_PHASE_WINDOWSERVER},
    capture_consent,
    event_cache::{Bounded, GaveUp},
    windows::{self, WindowDescription},
};
use core_graphics::display::CGDirectDisplayID;
use cua_driver_core::{
    accessibility::Frame,
    capture_warmup::CaptureWarmup,
    health_report::CaptureReadiness,
    image_utils::RgbaFrame,
    observations::{screenshot_size, WindowGeometry},
    os::{
        backing_scale, AttemptOutcome, Extent, RawCapture, Refusal, RefusalCode, ShotAttempt,
        ShotRead, ShotRecorder, ShotRequest, WindowShot,
    },
    single_flight::{Refusal as Turned, SingleFlight, Unanswered},
    tool_schema::CAPTURE_TIMEOUT_MS_DEFAULT,
};
use cursor_overlay::capture_exclusion::{
    capture_excluding_overlays, AgentOverlayCapture, ExclusionStart, OverlayCaptureExcluder,
    ResidualCheck,
};
use objc2::rc::autoreleasepool;
use std::{
    sync::{
        atomic::{AtomicBool, AtomicU8, Ordering},
        Arc, LazyLock,
    },
    time::{Duration, Instant},
};

const DEFAULT_TIMEOUT: Duration = Duration::from_millis(CAPTURE_TIMEOUT_MS_DEFAULT);
const DISPLAY_TIMEOUT: Duration = Duration::from_secs(5);
/// Trailing budget reserved for `SkyLight` on-Space fallback during both
/// `ScreenCaptureKit` busy-waits and live execution.
const SKYLIGHT_NEEDS: Duration = Duration::from_secs(1);

type Gate = LazyLock<Arc<SingleFlight>>;
const fn gate() -> Gate {
    LazyLock::new(|| Arc::new(SingleFlight::new(Duration::ZERO)))
}

/// Neither framework can cancel a call, and one that hangs holds its thread.
/// So each has one thread at a time; same-window ScreenCaptureKit captures
/// coalesce onto compatible in-flight work via [`coalesce`], and other callers
/// wait boundedly before falling back. `WINDOW_DESCRIBE` bounds post-capture
/// `describe_window` lookups the same way so a stalled WindowServer IPC cannot
/// block past the capture deadline.
static SCREENCAPTUREKIT: Gate = gate();
static SKYLIGHT: Gate = gate();
static WINDOW_DESCRIBE: Gate = gate();

/// Why a backend gave no image.
#[derive(Debug)]
struct Miss {
    outcome: AttemptOutcome,
    detail: String,
}

impl Miss {
    fn new(outcome: AttemptOutcome, detail: impl Into<String>) -> Self {
        let detail = detail.into();
        Self { outcome, detail }
    }

    fn error(detail: impl ToString) -> Self {
        Self::new(AttemptOutcome::Error, detail.to_string())
    }

    fn unanswered(name: &str, why: Unanswered, waited: Duration) -> Self {
        let ms = waited.as_millis();
        match why {
            Unanswered::TimedOut => Self::new(
                AttemptOutcome::Timeout,
                format!("{name} capture timed out after {ms} ms"),
            ),
            Unanswered::Refused(Turned::Busy {
                stalled: Some(since),
                ..
            }) => {
                let ms = since.elapsed().as_millis();
                Self::new(
                    AttemptOutcome::Stalled,
                    format!("a timed-out {name} worker is still blocked after {ms} ms"),
                )
            }
            Unanswered::Refused(_) => Self::new(
                AttemptOutcome::Busy,
                format!("{name} was busy with another capture for {ms} ms"),
            ),
            Unanswered::NotStarted(error) => {
                Self::error(format!("failed to start {name} worker: {error}"))
            }
            Unanswered::Lost => Self::error(format!("{name} worker ended without a result")),
        }
    }
}

/// Run `work` in its turn on the one thread of `gate`.
fn bounded<T: Send + 'static>(
    gate: &Gate,
    name: &str,
    deadline: Instant,
    work: impl FnOnce(&AtomicBool) -> anyhow::Result<T> + Send + 'static,
) -> Result<T, Miss> {
    let started = Instant::now();
    let work = move |gave_up: Arc<AtomicBool>| autoreleasepool(|_| work(&gave_up));
    match gate.run_next("cua-window-capture", deadline, work) {
        Ok(done) => done.map_err(|error| Miss::error(format!("{error:#}"))),
        Err(why) => Err(Miss::unanswered(name, why, started.elapsed())),
    }
}

/// The ways macOS captures a window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ShotBackend {
    Screencapturekit,
    Screencapture,
    Skylight,
}

impl ShotBackend {
    fn name(self) -> &'static str {
        match self {
            Self::Screencapturekit => "screencapturekit",
            Self::Screencapture => "screencapture",
            Self::Skylight => "skylight",
        }
    }
}

/// Execution share for `ScreenCaptureKit`. When `SkyLight` fallback is
/// eligible and strictly more than [`SKYLIGHT_NEEDS`] remains, subtract
/// [`SKYLIGHT_NEEDS`] so a slow capture leaves time for `SkyLight` without
/// extending the outer deadline.
fn sck_execution_share(left: Duration, skylight_eligible: bool) -> Duration {
    if skylight_eligible && left > SKYLIGHT_NEEDS {
        left.saturating_sub(SKYLIGHT_NEEDS)
    } else {
        left
    }
}

/// Portion of `share_deadline` still overlapping the trailing
/// [`SKYLIGHT_NEEDS`] reserve before `outer_deadline`, so a `Busy` wait stops
/// at `outer_deadline - SKYLIGHT_NEEDS` without subtracting the reserve a
/// second time after [`route_recording`] already carved it out.
fn sck_busy_wait_reserve(
    share_deadline: Instant,
    outer_deadline: Instant,
    off_space: bool,
) -> Duration {
    if off_space {
        return Duration::ZERO;
    }
    let Some(reserved_cutoff) = outer_deadline.checked_sub(SKYLIGHT_NEEDS) else {
        return SKYLIGHT_NEEDS;
    };
    share_deadline.saturating_duration_since(reserved_cutoff)
}

/// Ask one backend after the other within `deadline`, each with a share of
/// what is left, until one has an image. `None` when none had.
///
/// A prior stalled ScreenCaptureKit worker skips both remaining backends so
/// callers do not pile onto a wedged capture path. When a running on-Space
/// ScreenCaptureKit capture hits its capped deadline, `screencapture` is
/// skipped and `SkyLight` runs within the reserved [`SKYLIGHT_NEEDS`] window.
#[cfg(test)]
fn route<T>(
    off_space: bool,
    tool_off: bool,
    deadline: Instant,
    now: impl Fn() -> Instant,
    ask: impl FnMut(ShotBackend, Instant) -> Result<T, Miss>,
) -> (Option<T>, Vec<ShotAttempt>) {
    route_recording(
        off_space,
        tool_off,
        deadline,
        now,
        ask,
        &ShotRecorder::noop(),
    )
}

fn route_recording<T>(
    off_space: bool,
    tool_off: bool,
    deadline: Instant,
    now: impl Fn() -> Instant,
    mut ask: impl FnMut(ShotBackend, Instant) -> Result<T, Miss>,
    recorder: &ShotRecorder,
) -> (Option<T>, Vec<ShotAttempt>) {
    use ShotBackend::{Screencapture, Screencapturekit, Skylight};
    /// A subprocess needs this much, unless nothing comes after it.
    const TOOL_NEEDS: Duration = Duration::from_millis(1_500);

    let order = if off_space {
        [Skylight, Screencapturekit, Screencapture]
    } else {
        [Screencapturekit, Screencapture, Skylight]
    };
    let mut attempts = Vec::with_capacity(order.len());
    let mut sck_stalled = false;
    let mut sck_timed_out = false;
    let mut sck_busy = false;
    for (index, backend) in order.into_iter().enumerate() {
        let started = now();
        let left = deadline.saturating_duration_since(started);
        let last = order[index + 1..]
            .iter()
            .all(|next| *next == Screencapture && tool_off);
        let skip = |detail: &str| Err(Miss::new(AttemptOutcome::SkippedBudget, detail));
        let mut active = None;
        let answer = if left.is_zero() {
            skip("capture deadline expired")
        } else if backend == Screencapture && tool_off {
            Err(tool::off())
        } else if sck_stalled || (backend == Screencapture && sck_timed_out) {
            skip("skipped after ScreenCaptureKit timeout or stall")
        } else if backend == Screencapture && sck_busy {
            skip("skipped screencapture while ScreenCaptureKit capture is busy")
        } else if backend == Screencapture && !last && left < TOOL_NEEDS {
            skip("insufficient remaining budget for screencapture subprocess")
        } else {
            let share = match backend {
                _ if last => left,
                Screencapturekit if !off_space => sck_execution_share(left, true),
                Screencapture => left - SKYLIGHT_NEEDS.min(left * 2 / 3),
                _ => left * 7 / 10,
            };
            active = Some(recorder.begin(backend.name()));
            ask(backend, started + share)
        };
        let (image, outcome, detail) = match answer {
            Ok(image) => (Some(image), AttemptOutcome::Ok, None),
            Err(miss) => (None, miss.outcome, Some(miss.detail)),
        };
        sck_stalled |= backend == Screencapturekit && outcome == AttemptOutcome::Stalled;
        sck_timed_out |= backend == Screencapturekit && outcome == AttemptOutcome::Timeout;
        sck_busy |= backend == Screencapturekit && outcome == AttemptOutcome::Busy;
        let ms = now().saturating_duration_since(started).as_millis();
        let attempt = ShotAttempt {
            backend: backend.name(),
            ms: u64::try_from(ms).unwrap_or(u64::MAX),
            outcome,
            retake: false,
            detail,
        };
        recorder.record(attempt.clone());
        drop(active);
        attempts.push(attempt);
        if image.is_some() {
            return (image, attempts);
        }
    }
    (None, attempts)
}

/// Whether a declined `shared_display` attempt should hand the remaining
/// budget to native capture.
///
/// `shared_display` runs against the whole capture deadline, so it returns a
/// budget skip (`SkippedBudget`) only once WindowServer failed to answer its
/// metadata lookups in time. Starting cold ScreenCaptureKit and SkyLight
/// captures against that saturated WindowServer adds load and fails too, so
/// the capture ends there. Clean refusals (covered, off screen, stale, panel,
/// bounded panel-check timeout while capture budget remains, invalid frame,
/// ...), a wedged worker (`Stalled`) and worker start failures hand off.
fn shared_display_hands_off(skip: &ShotAttempt) -> bool {
    skip.outcome != AttemptOutcome::SkippedBudget
}

/// Try a caller-staged single-window frame first, then a caller-staged display
/// crop, returning immediately on acceptance. Declined attempts are recorded
/// and handed back so the caller can continue with the full `deadline` intact.
#[allow(clippy::type_complexity)]
fn try_staged_frames<W, D, FWindow, FDisplay>(
    window_handoff: Option<W>,
    display_handoff: Option<D>,
    deadline: Instant,
    recorder: &ShotRecorder,
    try_window: FWindow,
    try_display: FDisplay,
) -> Result<(ShotRead, Option<WindowDescription>), (Option<ShotAttempt>, Option<ShotAttempt>)>
where
    FWindow: FnOnce(W) -> Result<(RawCapture, WindowDescription), shared_display::SkipReason>,
    FDisplay: FnOnce(
        D,
        Instant,
    ) -> Result<
        (RawCapture, WindowDescription, shared_display::StepTimings),
        (shared_display::SkipReason, shared_display::StepTimings),
    >,
{
    let mut shared_window_skip = None;
    if let Some(handoff) = window_handoff {
        let attempt_started = Instant::now();
        let _stage = recorder.begin(shared_window::BACKEND_NAME);
        let elapsed_ms =
            || u64::try_from(attempt_started.elapsed().as_millis()).unwrap_or(u64::MAX);
        match try_window(handoff) {
            Ok((pixels, now)) => {
                let attempt = shared_window::ok_attempt(elapsed_ms());
                recorder.record(attempt.clone());
                let b = now.bounds.clone();
                return Ok((
                    ShotRead {
                        shot: Ok(WindowShot {
                            pixels,
                            extent: Extent::At(Frame::Points([b.x, b.y, b.width, b.height])),
                            composited: false,
                            overlay: None,
                        }),
                        attempts: vec![attempt],
                    },
                    Some(now),
                ));
            }
            Err(reason) => {
                let skip = shared_window::skip_attempt(reason, elapsed_ms());
                recorder.record(skip.clone());
                shared_window_skip = Some(skip);
            }
        }
    }
    let mut shared_display_skip = None;
    if let Some(handoff) = display_handoff {
        let attempt_started = Instant::now();
        let _stage = recorder.begin(shared_display::BACKEND_NAME);
        let elapsed_ms =
            || u64::try_from(attempt_started.elapsed().as_millis()).unwrap_or(u64::MAX);
        match try_display(handoff, deadline) {
            Ok((pixels, now, timings)) => {
                // `try_crop_window` already resolved and cached `seen`'s parent
                // via `parent::query_window_parent_cached_within` and confirmed
                // `now` matches `seen` (`window_id`, `pid`, `layer`, bounds),
                // so skip calling `parent::prewarm_if_eligible` a second time.
                let attempt = shared_display::ok_attempt(elapsed_ms(), &timings);
                recorder.record(attempt.clone());
                let b = now.bounds.clone();
                let mut attempts = Vec::with_capacity(2);
                if let Some(skip) = shared_window_skip {
                    attempts.push(skip);
                }
                attempts.push(attempt);
                return Ok((
                    ShotRead {
                        shot: Ok(WindowShot {
                            pixels,
                            extent: Extent::At(Frame::Points([b.x, b.y, b.width, b.height])),
                            composited: true,
                            overlay: None,
                        }),
                        attempts,
                    },
                    Some(now),
                ));
            }
            Err((reason, timings)) => {
                let skip =
                    shared_display::skip_attempt_with_timings(reason, elapsed_ms(), Some(&timings));
                recorder.record(skip.clone());
                shared_display_skip = Some(skip);
            }
        }
    }
    Err((shared_window_skip, shared_display_skip))
}

/// Run native capture routing after a `shared_display` attempt, unless it
/// was declined because WindowServer is saturated (see
/// [`shared_display_hands_off`]). With no staged frame (`None`) native
/// routing always runs, keeping the full SkyLight reserve.
fn route_after_shared_display<T>(
    off_space: bool,
    tool_off: bool,
    deadline: Instant,
    now: impl Fn() -> Instant,
    shared_display_skip: Option<ShotAttempt>,
    ask: impl FnMut(ShotBackend, Instant) -> Result<T, Miss>,
    recorder: &ShotRecorder,
) -> (Option<T>, Vec<ShotAttempt>) {
    let hand_off = shared_display_skip
        .as_ref()
        .is_none_or(shared_display_hands_off);
    let (taken, mut attempts) = if hand_off {
        route_recording(off_space, tool_off, deadline, now, ask, recorder)
    } else {
        (None, Vec::new())
    };
    if let Some(skip) = shared_display_skip {
        attempts.insert(0, skip);
    }
    (taken, attempts)
}

/// Why no backend had an image.
fn failure(window: u32, off_space: bool, attempts: &[ShotAttempt], took: Duration) -> Refusal {
    use AttemptOutcome::{Disabled, SkippedBudget, Timeout};
    // A `shared_display` budget skip ends the capture without native
    // fallback, so it counts as `timed_out` when no native backend ran; once
    // native backends ran, their own outcomes decide.
    let is_native = |attempt: &ShotAttempt| {
        attempt.backend != shared_display::BACKEND_NAME
            && attempt.backend != shared_window::BACKEND_NAME
    };
    let native_ran = attempts
        .iter()
        .any(|attempt| is_native(attempt) && attempt.outcome != Disabled);
    let late = |attempt: &ShotAttempt| match attempt.outcome {
        Timeout => true,
        SkippedBudget => is_native(attempt) || !native_ran,
        _ => false,
    };
    if attempts.iter().any(late) {
        let detail = format!("the capture took over {} ms", took.as_millis());
        return no_image(detail).reason("timed_out");
    }
    let named = attempts.iter().filter_map(|attempt| {
        let detail = attempt.detail.as_deref()?;
        Some(format!("{}: {detail}", attempt.backend))
    });
    let named = named.collect::<Vec<_>>().join("; ");
    no_image(if off_space {
        format!("window {window} is on another Space; {named}")
    } else {
        format!("window {window} capture failed: {named}")
    })
}

fn no_image(detail: String) -> Refusal {
    Refusal::new(RefusalCode::CaptureUnavailable, detail)
}

fn has_verified_pixels(image: &RgbaFrame) -> bool {
    !image.is_empty() && !pixels::is_transparent(image)
}

/// Capture `seen` and return the post-capture [`WindowDescription`] confirmed
/// by WindowServer so callers can reuse it without issuing another
/// `describe_window` IPC. An image without a confirmed rectangle is no use.
///
/// In-flight stages and each completed [`ShotAttempt`] are reported into
/// `recorder` immediately so diagnostics survive if the caller's outer wait
/// expires before capture ends.
pub(crate) fn window_with_description(
    seen: &WindowDescription,
    seen_at: Instant,
    off_space: bool,
    request: ShotRequest,
    recorder: &ShotRecorder,
) -> (ShotRead, Option<WindowDescription>) {
    capture_window(seen, seen_at, off_space, request, true, recorder)
}

fn capture_window(
    seen: &WindowDescription,
    seen_at: Instant,
    off_space: bool,
    request: ShotRequest,
    warm_parent: bool,
    recorder: &ShotRecorder,
) -> (ShotRead, Option<WindowDescription>) {
    let ShotRequest { cap, deadline, .. } = request;
    let started = Instant::now();
    let left = deadline.saturating_duration_since(started);
    {
        let _consent = recorder.begin("consent");
        if let Some(reason) = capture_consent::capture_blocked_reason_within(left) {
            let unread = reason.starts_with(capture_consent::CONSENT_UNREADABLE_CODE);
            let attempt = ShotAttempt {
                backend: "consent",
                ms: started.elapsed().as_millis() as u64,
                outcome: if unread {
                    AttemptOutcome::Timeout
                } else {
                    AttemptOutcome::Error
                },
                retake: false,
                detail: Some(reason.clone()),
            };
            recorder.record(attempt.clone());
            return (
                ShotRead {
                    shot: Err(no_image(reason)),
                    attempts: vec![attempt],
                },
                None,
            );
        }
    }
    // Consume both single-use handoffs up front so a later retake cannot reuse
    // an older staged display frame after a staged window frame was returned.
    let window_handoff = cua_driver_core::desktop_state::Dispatch::take_window_frame();
    let display_handoff = cua_driver_core::desktop_state::Dispatch::take_display_frame();
    let (shared_window_skip, shared_display_skip) = match try_staged_frames(
        window_handoff,
        display_handoff,
        deadline,
        recorder,
        |handoff| {
            let info = handoff
                .info
                .as_ref()
                .ok_or(shared_display::SkipReason::InvalidFrame)?;
            let now_uptime =
                shared_window::current_uptime_ns().ok_or(shared_display::SkipReason::Stale)?;
            shared_window::try_use_window_frame(
                seen,
                off_space,
                &handoff.root,
                &handoff.path,
                info,
                now_uptime,
            )
        },
        |handoff, d| {
            shared_display::try_crop_window(
                seen,
                seen_at,
                off_space,
                &handoff.root,
                &handoff.path,
                handoff.info.as_ref(),
                d,
            )
        },
    ) {
        Ok(done) => return done,
        Err(skips) => skips,
    };
    let id = seen.window_id;
    let unplaced = |image: RgbaFrame| {
        let native = image.dimensions().map_err(Miss::error)?;
        Ok((RawCapture { image, native }, None))
    };
    let ask = |backend, share_deadline| match backend {
        ShotBackend::Screencapture => {
            tool::capture(tool::Target::Window(id), share_deadline).and_then(unplaced)
        }
        ShotBackend::Skylight => {
            let expected = off_space.then_some((seen.bounds.width, seen.bounds.height));
            bounded(&SKYLIGHT, "SkyLight", share_deadline, move |_| {
                backing_store(id, expected)
            })
            .and_then(unplaced)
        }
        ShotBackend::Screencapturekit => {
            let asked = Instant::now();
            let reserve = sck_busy_wait_reserve(share_deadline, deadline, off_space);
            let captured = coalesce::capture_window(seen, cap, share_deadline, reserve)?;
            WARMUP.mark_ready(asked.elapsed().as_millis() as u64);
            Ok((
                RawCapture {
                    image: captured.image,
                    native: captured.native_size,
                },
                Some(captured.verified_window),
            ))
        }
    };
    let (taken, mut attempts) = route_after_shared_display(
        off_space,
        tool::disabled(),
        deadline,
        Instant::now,
        shared_display_skip,
        ask,
        recorder,
    );
    if let Some(skip) = shared_window_skip {
        attempts.insert(0, skip);
    }
    let (read, verified) = finalize_capture(
        id,
        off_space,
        taken,
        attempts,
        || started.elapsed(),
        || {
            let _stage = recorder.begin("window_describe");
            describe_window_bounded(id, deadline)
        },
    );
    if warm_parent {
        if let (Ok(shot), Some(now)) = (&read.shot, &verified) {
            let _stage = recorder.begin("parent_prewarm");
            parent::prewarm_if_eligible(
                now,
                seen.layer,
                has_verified_pixels(&shot.pixels.image),
                cua_driver_core::desktop_state::DesktopMode::foreground(),
                deadline,
            );
        }
    }
    (read, verified)
}

/// Look up `id` live behind [`WINDOW_DESCRIBE`], coalescing with any compatible
/// in-flight `describe_window` IPC and never blocking past `deadline`.
fn describe_window_bounded(id: u32, deadline: Instant) -> Bounded<Option<WindowDescription>> {
    describe_window_within(&WINDOW_DESCRIBE, id, deadline, |id, deadline| {
        windows::describe_window_coalesced_within(id, Some(deadline))
    })
}

/// Look up `id` without blocking past `deadline`, returning [`Bounded::TimedOut`]
/// immediately once the deadline has elapsed or a prior timed-out lookup is still
/// holding `gate`.
///
/// Running the coalesced lookup behind a [`SingleFlight`] gate ensures even a
/// fresh single-flight leader cannot block the caller past `deadline` while
/// WindowServer is stalled, and caps stranded workers to one at a time.
fn describe_window_within(
    gate: &Arc<SingleFlight>,
    id: u32,
    deadline: Instant,
    describe: impl FnOnce(u32, Instant) -> Bounded<Option<WindowDescription>> + Send + 'static,
) -> Bounded<Option<WindowDescription>> {
    if id == 0 {
        return Bounded::Ready(None);
    }
    if Instant::now() >= deadline {
        return Bounded::TimedOut;
    }
    match gate.run_next("cua-window-describe", deadline, move |gave_up| {
        if gave_up.load(Ordering::Acquire) {
            return Bounded::TimedOut;
        }
        autoreleasepool(|_| describe(id, deadline))
    }) {
        Ok(bounded) => bounded,
        Err(_) => Bounded::TimedOut,
    }
}

/// Resolve the routed capture outcome using a bounded post-capture window lookup.
///
/// A timed-out lookup never returns unconfirmed pixels and never misreports a
/// window as gone (`WindowNotFound`): an unplaced shot fails closed with
/// `timed_out`, while a failed capture preserves its backend `attempts` and
/// diagnostic refusal.
fn finalize_capture(
    id: u32,
    off_space: bool,
    taken: Option<(RawCapture, Option<WindowDescription>)>,
    attempts: Vec<ShotAttempt>,
    took: impl FnOnce() -> Duration,
    describe: impl FnOnce() -> Bounded<Option<WindowDescription>>,
) -> (ShotRead, Option<WindowDescription>) {
    let confirmed = |now: Option<WindowDescription>| match now {
        Some(now) => Bounded::Ready(Some(now)),
        None => describe(),
    };
    let gone = || Err(windows::gone(id));
    let mut verified = None;
    let shot = match taken {
        Some((pixels, now)) => match confirmed(now) {
            Bounded::Ready(Some(now)) => {
                let b = now.bounds.clone();
                verified = Some(now);
                Ok(WindowShot {
                    pixels,
                    extent: Extent::At(Frame::Points([b.x, b.y, b.width, b.height])),
                    composited: false,
                    overlay: None,
                })
            }
            Bounded::Ready(None) => gone(),
            Bounded::TimedOut => Err(no_image(format!(
                "the capture took over {} ms: window {id} could not be confirmed before the deadline",
                took().as_millis()
            ))
            .reason("timed_out")),
        },
        None => match confirmed(None) {
            Bounded::Ready(None) => gone(),
            Bounded::Ready(Some(_)) | Bounded::TimedOut => {
                Err(failure(id, off_space, &attempts, took()))
            }
        },
    };
    (ShotRead { shot, attempts }, verified)
}

impl From<sck::Shot> for RawCapture {
    fn from(shot: sck::Shot) -> Self {
        Self {
            image: shot.frame,
            native: shot.native,
        }
    }
}

/// What WindowServer keeps of a window. The backing store of one that hangs
/// over a display edge can be cut off there: with a size to `expect`, other
/// backends are still to come, and a wrong image is refused.
fn backing_store(window: u32, expect: Option<(f64, f64)>) -> anyhow::Result<RgbaFrame> {
    let image = crate::input::skylight::hw_capture_window(window)
        .ok_or_else(|| anyhow::anyhow!("SLSHWCaptureWindowList returned no image"))?;
    if let Some(size) = expect {
        let taken = (image.width() as u32, image.height() as u32);
        backing_scale(size, taken).map_err(|wrong| {
            anyhow::anyhow!("SLSHWCaptureWindowList returned a cut-off image: {wrong}")
        })?;
    }
    pixels::of_window_server(&image)
}

/// Capture a window as it is now, at its own size.
pub fn screenshot_window_image(window_id: u32) -> anyhow::Result<RgbaFrame> {
    let seen = windows::describe_window(window_id)
        .ok_or_else(|| anyhow::anyhow!("WindowServer lists no window {window_id}"))?;
    native_image(&seen).map_err(Into::into)
}

pub(crate) fn native_image(seen: &WindowDescription) -> Result<RgbaFrame, Refusal> {
    match native_image_within(seen, None) {
        Bounded::Ready(result) => result,
        Bounded::TimedOut => unreachable!("unbounded capture cannot time out"),
    }
}

pub(crate) fn native_image_within(
    seen: &WindowDescription,
    deadline: Option<Instant>,
) -> Bounded<Result<RgbaFrame, Refusal>> {
    let now = Instant::now();
    if deadline.is_some_and(|d| now >= d) {
        return Bounded::TimedOut;
    }
    let off_space = windows::on_current_space_for_description(seen) == Some(false);
    let default_deadline = now + DEFAULT_TIMEOUT;
    let effective_deadline = deadline.map_or(default_deadline, |d| d.min(default_deadline));
    let request = ShotRequest {
        cap: 0,
        deadline: effective_deadline,
        image_only: true,
    };
    let result = capture_window(seen, now, off_space, request, false, &ShotRecorder::noop())
        .0
        .shot
        .map(|shot| shot.pixels.image);
    if result.is_err() && deadline.is_some_and(|d| Instant::now() >= d) {
        return Bounded::TimedOut;
    }
    Bounded::Ready(result)
}

/// Pixels per point of the display a window is on.
pub(crate) fn window_display_scale(window: &WindowDescription) -> Option<f64> {
    displays::scale_of(window, &displays::active())
}

/// How large a capture of a window is, and how that is known without one.
pub(crate) struct KnownSize {
    pub pixels: (u32, u32),
    pub scale: f64,
    pub source: &'static str,
}

/// Why the size of a window is not known without a capture.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SizeUnknown {
    /// The size is not certain, or a capture would be refused: take one.
    NeedsCapture(&'static str),
    /// The Open/Save panel-service check did not answer in time (either its
    /// own limit elapsed or a caller deadline expired during the panel check).
    /// A capture would wait on it again.
    PanelServiceTimedOut,
}

pub(crate) fn not_a_panel(is_panel: Result<bool, GaveUp>) -> Result<(), SizeUnknown> {
    match is_panel {
        Ok(false) => Ok(()),
        Ok(true) => Err(SizeUnknown::NeedsCapture("it is an Open or Save panel")),
        Err(GaveUp) => Err(SizeUnknown::PanelServiceTimedOut),
    }
}

/// What a capture of `window` would measure, or why that is unknown. Returns
/// [`Bounded::TimedOut`] if a single-flight display or parent lookup reaches
/// `deadline`, and [`SizeUnknown::PanelServiceTimedOut`] when the Open/Save
/// panel-service check times out or gives up.
pub(crate) fn known_window_size_within_phase(
    window: &WindowDescription,
    deadline: Option<Instant>,
    phase: Option<&AtomicU8>,
) -> Bounded<Result<KnownSize, SizeUnknown>> {
    let Bounded::Ready(displays) = displays::active_within(deadline) else {
        return Bounded::TimedOut;
    };
    let sized = |source| {
        move |(pixels, scale)| KnownSize {
            pixels,
            scale,
            source,
        }
    };
    let needs_capture = |why| Bounded::Ready(Err(SizeUnknown::NeedsCapture(why)));
    let known = match shown_size(window, &displays, screenshot_size) {
        Some(shown) => sized("screenshot")(shown),
        None => {
            let Some(certain) = displays::certain_size(window, &displays).map(sized("computed"))
            else {
                return needs_capture("no screenshot of it, and its bounds do not tell");
            };
            if windows::on_current_space_for_description(window) == Some(false) {
                return needs_capture("it is on another Space");
            }
            certain
        }
    };
    // Attached sheets, child windows and Open/Save panels are what a capture
    // has shown as something other than their bounds (#2237, #9254).
    let Bounded::Ready(parent) = parent::query_window_parent_cached_within(window, deadline) else {
        return Bounded::TimedOut;
    };
    if parent != Some(None) {
        return needs_capture("it has a parent, or none could be read");
    }
    if let Some(phase) = phase {
        phase.store(GATE_PHASE_PANEL_SERVICE, Ordering::Release);
    }
    let panel = windows::is_open_save_panel_within(window, deadline);
    if let Some(phase) = phase {
        phase.store(GATE_PHASE_WINDOWSERVER, Ordering::Release);
    }
    let Bounded::Ready(is_panel) = panel else {
        return Bounded::Ready(Err(SizeUnknown::PanelServiceTimedOut));
    };
    if let Err(unknown) = not_a_panel(is_panel) {
        return Bounded::Ready(Err(unknown));
    }
    if refuse_without_direct_capture_consent().is_err() {
        return needs_capture("captures have no consent");
    }
    if !crate::permissions::status::screen_recording_granted_cached() {
        return needs_capture("Screen Recording is not granted");
    }
    Bounded::Ready(Ok(known))
}

/// The size and scale the last screenshot of an ordinary visible window
/// proved, while its size and its display's scale are the same. It covers a
/// window that hangs over the edge of its display, whose bounds alone do not
/// say what a capture shows.
fn shown_size(
    window: &WindowDescription,
    displays: &[displays::Display],
    screenshot: impl FnOnce(i32, u64, WindowGeometry) -> Option<(u32, u32)>,
) -> Option<((u32, u32), f64)> {
    if window.layer != 0 || !window.is_on_screen || window.alpha <= 0.0 {
        return None;
    }
    let size = (window.bounds.width, window.bounds.height);
    let geometry = WindowGeometry::new(size, displays::scale_of(window, displays)?);
    let pixels = screenshot(window.pid, u64::from(window.window_id), geometry)?;
    Some((pixels, backing_scale(size, pixels).ok()?))
}

fn display_native(
    id: CGDirectDisplayID,
    leave_out: Vec<u32>,
    cap: u32,
    policy: Option<&cua_driver_core::CaptureFilter>,
) -> anyhow::Result<RawCapture> {
    let policy = policy.cloned();
    let deadline = Instant::now() + DISPLAY_TIMEOUT;
    bounded(
        &SCREENCAPTUREKIT,
        "ScreenCaptureKit",
        deadline,
        move |gave_up| sck::display(id, &leave_out, cap, policy.as_ref(), gave_up),
    )
    .map(RawCapture::from)
    .map_err(|miss| anyhow::anyhow!(miss.detail))
}

/// The tool cannot scale or exclude windows. Use it only after a native miss.
fn display_tool(id: CGDirectDisplayID) -> anyhow::Result<RawCapture> {
    let image = tool::capture(tool::Target::Display(id), Instant::now() + DISPLAY_TIMEOUT)
        .map_err(|miss| anyhow::anyhow!(miss.detail))?;
    RawCapture::whole(image)
}

pub(crate) fn screenshot_display_image() -> anyhow::Result<RgbaFrame> {
    refuse_without_direct_capture_consent()?;
    let id = displays::main_id();
    match display_native(id, Vec::new(), 0, None) {
        Err(error) if !tool::disabled() => {
            tracing::warn!("ScreenCaptureKit display capture failed: {error:#}");
            display_tool(id)
        }
        result => result,
    }
    .map(|capture| capture.image)
}

/// Name reported in `agent_overlay_capture.method` for the macOS mechanism.
const OVERLAY_EXCLUSION_METHOD: &str = "screencapturekit_excluding_windows";

/// The capture itself leaves the overlay window out, so the cursor never
/// flickers for the user and external recorders keep seeing it.
struct OverlayExcluder;

impl OverlayCaptureExcluder for OverlayExcluder {
    type Hidden = Vec<u32>;

    fn exclude(&self) -> ExclusionStart<Self::Hidden> {
        let windows = crate::cursor::overlay::overlay_window_ids();
        if windows.is_empty() || !cursor_overlay::OVERLAY.may_show_pixels() {
            return ExclusionStart::NotPresent { hold: None };
        }
        ExclusionStart::Excluded {
            method: OVERLAY_EXCLUSION_METHOD,
            hidden: windows,
        }
    }

    fn restore(&self, _windows: Self::Hidden) {}
}

/// Capture the selected display for the agent, with the driver's cursor overlay
/// left out. `screencapture` cannot leave a window out and costs a process
/// and a file, so it is only the fallback, and says so.
pub(crate) fn display_without_overlay(
    id: CGDirectDisplayID,
    cap: u32,
    policy: Option<&cua_driver_core::CaptureFilter>,
) -> anyhow::Result<(RawCapture, AgentOverlayCapture)> {
    refuse_without_direct_capture_consent()?;
    crate::display_awake::wake_for_capture(id)?;
    let generation = crate::os::screen::display_changes();
    let captured = capture_excluding_overlays(&OverlayExcluder, |overlay| {
        let error = match display_native(id, overlay.cloned().unwrap_or_default(), cap, policy) {
            Ok(image) => return Ok((image, ResidualCheck::Clean)),
            // The fallback is this same capture.
            Err(error) if overlay.is_none() && tool::disabled() => return Err(error),
            Err(error) => error,
        };
        tracing::warn!("ScreenCaptureKit display capture failed: {error:#}");
        let image = if tool::disabled() {
            display_native(id, Vec::new(), cap, policy)?
        } else if let Some(policy) = policy {
            visibility::masked(id, policy, || display_tool(id))?
        } else {
            display_tool(id)?
        };
        let residual = match overlay {
            None => ResidualCheck::Clean,
            Some(_) => ResidualCheck::Residual {
                reason: format!(
                    "ScreenCaptureKit could not capture the display without the overlay window \
                     ({error:#}); the full-display fallback includes every on-screen window"
                ),
            },
        };
        Ok((image, residual))
    })?;
    anyhow::ensure!(
        generation == crate::os::screen::display_changes(),
        "display configuration changed during capture. Call get_desktop_state again"
    );
    Ok(captured)
}

/// Skip an implicit capture that would make macOS show its one-time
/// direct-capture consent over the user's window (CUA-1792).
fn refuse_without_direct_capture_consent() -> anyhow::Result<()> {
    match capture_consent::capture_blocked_reason() {
        Some(reason) => Err(anyhow::anyhow!(reason)),
        None => Ok(()),
    }
}

/// Take one tiny frame of the main display through ScreenCaptureKit, so that
/// the consent appears during the explicit grant flow, while the user expects
/// system prompts, and not later over their window.
pub fn capture_probe_frame() -> bool {
    crate::display_awake::wake_for_capture(displays::main_id()).is_ok() && sck::probe()
}

const WARMUP_TIMEOUT: Duration = Duration::from_secs(10);

static WARMUP: CaptureWarmup = CaptureWarmup::new();

/// Ready only once a ScreenCaptureKit capture has completed in this process.
/// Never starts one.
pub fn capture_readiness() -> CaptureReadiness {
    WARMUP.readiness()
}

/// Warm ScreenCaptureKit up in the background, once Screen Recording and the
/// direct-capture consent are granted, so that no system prompt appears.
pub fn start_capture_warmup() {
    let blocked = || {
        if !crate::permissions::status::screen_recording_granted() {
            Some("screen_recording_not_granted")
        } else if !capture_consent::direct_capture_consented() {
            Some("direct_capture_consent_not_recorded")
        } else {
            None
        }
    };
    let probe = || {
        let deadline = Instant::now() + WARMUP_TIMEOUT;
        bounded(&SCREENCAPTUREKIT, "ScreenCaptureKit", deadline, |_| {
            Ok(capture_probe_frame())
        })
        .map_err(|miss| match miss.outcome {
            AttemptOutcome::Timeout => "probe_timed_out",
            AttemptOutcome::Stalled => "worker_stalled",
            AttemptOutcome::Busy => "worker_busy",
            _ => "probe_failed",
        })
    };
    let _ = WARMUP.start("cua-sck-warmup", blocked, probe);
}

#[cfg(test)]
mod tests;
