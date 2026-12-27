// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `OsBackend::observe`: one window's accessibility tree and picture, read at
//! the same time under the caller's deadlines.
//!
//! A read asks WindowServer who owns the window before it touches the app, and
//! again once both parts are in. Whoever asked with the wrong pid, or about a
//! window that is gone, gets a refusal and neither part (#2237).

use std::time::{Duration, Instant};

use cua_driver_core::accessibility::{Node, Projection};
use cua_driver_core::background_input::{
    background_input_capability_report, BackgroundAction, BackgroundTargetFacts, ElementAncestry,
    ExactWindowTarget, WindowServerOwnership, SCREEN_LOCKED_HINT,
};
use cua_driver_core::observations::{Rows, WindowGeometry};
use cua_driver_core::os_backend::{
    CapturedFrame, Delivered, FrameFailure, FrameSize, NativeTree, RawFrame, RawTree,
    RawWindowObservation, Refusal, WindowRead, WindowTarget,
};
use cua_driver_core::single_flight::SharedCall;
use cua_driver_core::walk_budget::{WalkBudget, WalkOutcome, WalkStop};
use serde_json::{json, Value};

use super::px_frame::{validate_capture_frame, PxFrameError};
use crate::ax::snapshot::AxSnapshot;
use crate::ax::tree::{AXNode, TreeWalkResult};
use crate::ax::WindowScope;
use crate::capture::{remaining_budget, CaptureFailure, CapturedImage, CapturedWindow};
use crate::windows::{OwnedWindow, WindowDescription, WindowOwner};

/// Slack past `timeout_ms` before the walk task is abandoned: one in-flight AX
/// call may still be waiting on its messaging timeout.
const AX_WALK_BACKSTOP_GRACE: Duration = Duration::from_secs(5);

/// Slack past the capture deadline for the worker that enforces it to report.
const CAPTURE_WAIT_GRACE: Duration = Duration::from_millis(250);

/// How long everything after the walk and the capture may take together: the
/// second ownership check, the display scale and the advisory reports.
const POST_CAPTURE_PROBE_BUDGET: Duration = Duration::from_millis(500);

/// Reads slower than this leave a line with their timings in the log.
const SLOW_WINDOW_STATE_LOG_MS: u64 = 3_000;

/// The most a first ownership lookup may take, however long the caller is
/// willing to wait for the read itself.
const MAX_OWNERSHIP_TIMEOUT: Duration =
    Duration::from_millis(cua_driver_core::tool_schema::CAPTURE_TIMEOUT_MS_DEFAULT);

/// The AX walker's own caps, which bound the saved walk defaults.
pub(crate) const WALK_LIMITS: cua_driver_core::walk_defaults::WalkLimits =
    cua_driver_core::walk_defaults::WalkLimits {
        max_elements: crate::ax::tree::DEFAULT_MAX_ELEMENTS,
        max_depth: Some(crate::ax::tree::DEFAULT_MAX_DEPTH),
    };

/// The ownership lookup in flight, so that retries while WindowServer hangs
/// wait on the thread already blocked there instead of adding one each.
static OWNERSHIP: SharedCall<(i32, u32), Result<OwnedWindow, WindowOwner>> = SharedCall::new();

impl super::backend::Native {
    pub(super) async fn observe_window(
        &self,
        read: &WindowRead,
    ) -> Result<RawWindowObservation<AxSnapshot>, Refusal> {
        let call_started = Instant::now();
        let WindowRead {
            ref call,
            pid,
            window_id,
            timeout_ms,
            capture_timeout_ms,
            should_capture,
            max_image_dimension,
            defaults: walk_defaults,
            ref view,
            ..
        } = *read;
        let pid =
            i32::try_from(pid).map_err(|_| Refusal::failed("pid is out of range for macOS."))?;
        let window_id = window_id.expect("macOS window id checked at ingress") as u32;
        let observation_only = view.observation_only;
        let want_tree = view.options.tree_read;
        let timeout_ms = walk_defaults.resolve_timeout(timeout_ms, None);
        let max_dim = max_image_dimension.unwrap_or_else(|| {
            let config = self.state.config.read().unwrap();
            let sessions = &self.state.session_config;
            sessions.effective_max_image_dimension(call.session(), &config)
        });

        let budget = ownership_budget(should_capture, want_tree, timeout_ms, capture_timeout_ms);
        let OwnedWindow {
            description,
            on_current_space,
        } = require_owned_window(pid, window_id, budget).await?;
        crate::events::adopt_observed_window(&description);
        let preflight_ms = elapsed_ms(call_started);

        // ScreenCaptureKit and the accessibility walk use separate system
        // services, so the two run at once.
        let off_space = on_current_space == Some(false);
        let capture_budget = Duration::from_millis(capture_timeout_ms);
        let capture = should_capture.then(|| {
            let deadline = Instant::now() + capture_budget;
            let task = tokio::task::spawn_blocking(move || {
                verified_capture(&description, deadline, |window| {
                    crate::capture::screenshot_window_within(window, deadline, off_space, max_dim)
                })
            });
            finish_capture(window_id, capture_budget, task)
        });
        // A search, a driver-internal check and a full read look at every row;
        // an ordinary read lists the rows a person could see.
        let query = view.key.query.clone();
        let every_row = observation_only
            || view.options.full_output
            || query.as_deref().is_some_and(|q| !q.trim().is_empty());
        let budget = WalkBudget::new(timeout_ms, view.key.max_elements);
        let max_depth = view.key.max_depth;
        let walk = want_tree.then(|| {
            let task = tokio::task::spawn_blocking(move || {
                let tree = crate::ax::tree::walk_tree_reaching(
                    pid,
                    Some((window_id, WindowOwner::SamePid)),
                    query.as_deref(),
                    max_depth.unwrap_or(crate::ax::tree::DEFAULT_MAX_DEPTH),
                    budget,
                    every_row,
                    crate::ax::tree::WalkPacing::Interactive,
                );
                let rows = AxSnapshot::from_nodes(&tree.nodes);
                (tree, rows)
            });
            finish_walk(pid, timeout_ms, should_capture, task)
        });
        let (capture, walk) = tokio::join!(when(capture), when(walk));
        let walk = walk.transpose()?;
        let (capture, capture_ms) = capture.unzip();
        let (shot, mut failure) = match capture {
            Some(Ok(shot)) => (Some(shot), None),
            Some(Err(failure)) => (None, Some(failure)),
            None => (None, None),
        };

        // The window can close or change hands while it is read: what both
        // parts show counts only if `pid` still owns it now.
        let deadline = Instant::now() + POST_CAPTURE_PROBE_BUDGET;
        let live = match &shot {
            Some(shot) => Lookup::Found(shot.window.clone()),
            None => {
                let read = move || crate::windows::describe_window(window_id);
                Lookup::from(within(deadline, read).await)
            }
        };
        let (tree, rows, walk_error, walk_ms) = match walk {
            Some(walk) => (Some(walk.tree), walk.rows, walk.unanswered, walk.ms),
            None => (None, None, None, 0),
        };
        let scope = tree.as_ref().and_then(|tree| tree.window_scope.clone());
        if let Some(lost) = lost_window(pid, &live, scope.as_ref()) {
            if let Some(refusal) = window_scope_refusal(pid, window_id, &lost) {
                return Err(refusal);
            }
        }
        if let Lookup::Found(window) = &live {
            crate::events::adopt_observed_window(window);
        }
        if let (Some(failure), Lookup::Gone) = (&mut failure, &live) {
            // A larger capture_timeout_ms does not bring a closed window back.
            failure.error = PxFrameError::WindowNotFound { window_id };
            failure.timed_out = false;
        }
        if let Some(failure) = &failure {
            tracing::warn!(
                "Screenshot frame could not be verified for window {window_id}: {failure:?}"
            );
        }
        let launch_wait_ms = tree.as_ref().map_or(0, |tree| tree.launch_wait_ms);
        let mut report = ReadReport {
            pid,
            window_id,
            call_started,
            preflight_ms,
            ax_launch_wait_ms: launch_wait_ms,
            ax_walk_ms: walk_ms.saturating_sub(launch_wait_ms),
            capture_ms,
            capture_backend: shot.as_ref().map(|shot| shot.backend.name()),
            capture_timed_out: failure.as_ref().is_some_and(|failure| failure.timed_out),
            background: None,
        };
        let failure = failure.map(|failure| frame_failure(&failure.error, failure.timed_out));

        let target = WindowTarget::new(pid as u32, u64::from(window_id));
        let mut observation = RawWindowObservation::new(target);
        observation.unanswered = walk_error;
        // A screenshot-only read adds an image but no rows, so the tokens of
        // the last walk stay valid.
        observation.rows = scoped_snapshot_rows(scope.as_ref(), rows);
        if shot.is_none() && (tree.is_none() || observation.unanswered.is_some()) {
            observation.frame = failure.map_or(RawFrame::NotRequested, RawFrame::Failed);
            observation.report = Some(Box::new(move |out, image| report.write(out, image)));
            return Ok(observation);
        }
        if let Lookup::Found(window) = &live {
            if !observation_only && failure.is_none() {
                let size = (window.bounds.width, window.bounds.height);
                let window = window.clone();
                let scale = within(deadline, move || {
                    crate::capture::window_display_scale(&window)
                });
                observation.geometry = scale
                    .await
                    .flatten()
                    .map(|scale| WindowGeometry::new(size, scale));
            }
        }

        let mut fields = json!({});
        if let Some(tree) = &tree {
            tree.walk.apply(&mut fields);
            if let Some(summary) = &tree.ax_enumeration {
                fields["ax_enumeration"] = json!({
                    "children_count": summary.children_count,
                    "windows_count": summary.windows_count,
                    "union_count": summary.union_count,
                    "ax_window_count": summary.ax_window_count,
                    "mapped_window_count": summary.mapped_window_count,
                });
            }
        }
        let degradation = tree.as_ref().map_or(Degradation::None, |tree| {
            let elements = tree.nodes.iter().filter(|n| n.element_index.is_some());
            degradation_for(elements.count(), scope.as_ref(), tree.walk.stop)
        });
        // Asked only when something is missing that a lock would explain.
        let locked = if degradation == Degradation::None {
            Lock::NotAsked
        } else {
            let left = remaining_budget(deadline).unwrap_or_default();
            let read = move || crate::session::screen_locked_fresh_bounded(left);
            Lock::from(within(deadline, read).await.flatten())
        };
        let degradation = explain_locked_screen(degradation, locked == Lock::Locked);
        // An app's own popup (a menu in its own borderless window) is held in
        // the tree of the window that opened it (#7672).
        let on_screen = matches!(&live, Lookup::Found(window) if window.is_on_screen);
        let host = match degradation {
            Degradation::AxWindowUnresolved { .. } if on_screen => {
                let left = remaining_budget(deadline).unwrap_or_default();
                let host = crate::ax::popup_host::popup_host_window_bounded(pid, window_id);
                tokio::time::timeout(left, host).await.ok().flatten()
            }
            _ => None,
        };
        degradation.explain(&mut fields, pid, window_id, timeout_ms, host);

        // Which input routes would work now. It advises only: every action
        // checks again. A display-only frame cannot ground input, and previews
        // poll several times a second.
        if !view.display_only
            && (observation_only || view.options.retains_background_input(&fields))
        {
            let action = super::window_keyboard_action(BackgroundAction::GenericKey);
            let stop = tree.as_ref().and_then(|tree| tree.walk.stop);
            let facts = match settled_background_facts(&live, locked, scope.as_ref(), stop) {
                Settled::Facts(facts) => Some(facts),
                Settled::Unknown => None,
                Settled::Probe(window) => {
                    let probe = move || probe_background_facts(pid, window, action, deadline);
                    within(deadline, probe).await.flatten()
                }
            };
            if facts.is_none() {
                tracing::warn!(
                    pid,
                    window_id,
                    "omitting background_input: a probe timed out"
                );
            }
            report.background = facts.map(|facts| (facts, action));
        }

        // Which app and window this is, also when no tree says so.
        if let Lookup::Found(window) = &live {
            if !window.app_name.is_empty() {
                fields["app_name"] = json!(window.app_name);
            }
            if !window.title.is_empty() {
                fields["window_title"] = json!(window.title);
            }
        }
        let chromium = chromium_browser_window(pid);
        if off_space {
            fields["on_current_space"] = json!(false);
            // The scan reads the app bundle, which can sit on a slow volume.
            let until = Instant::now() + Duration::from_millis(timeout_ms);
            let own_renderer =
                !chromium && within(until, move || own_renderer_app(pid)).await == Some(true);
            if let Some(note) = off_space_staleness_note(chromium, own_renderer) {
                fields["off_space_staleness"] = json!(note);
                observation.notes.push(note.to_owned());
            }
        }
        if let Some(tree) = &tree {
            if tree.nodes.iter().any(AXNode::is_page_content) {
                crate::ax::enablement::web_content_seen(pid);
            } else if crate::ax::enablement::web_content_pending(pid) {
                fields["web_content_pending"] = json!(WEB_CONTENT_PENDING_NOTE);
                observation.notes.push(WEB_CONTENT_PENDING_NOTE.to_owned());
            }
        }
        cua_driver_core::window_inspection::mark_browser_chrome_capture_coverage(
            &mut fields,
            chromium.then_some(
                cua_driver_core::window_inspection::BrowserChromeCaptureCoverage::MayBeIncomplete,
            ),
        );

        let bounds = shot.as_ref().map(|shot| shot.window.bounds.clone());
        observation.tree = tree.map(|mut walk| RawTree {
            markdown: std::mem::take(&mut walk.tree_markdown),
            preamble: "\n\n".to_owned(),
            // AX child reads can fail independently of the element/depth caps.
            complete: false,
            note: None,
            nodes: Box::new(AxRows {
                pid,
                walk,
                scope_matched: scope.as_ref().is_none_or(WindowScope::is_matched),
                bounds,
            }),
        });
        observation.frame = match (shot, failure) {
            (Some(shot), _) => RawFrame::Captured(shot.into_frame(max_dim)),
            (None, Some(failure)) => RawFrame::Failed(failure),
            (None, None) => RawFrame::NotRequested,
        };
        observation.metadata = fields;
        observation.report = Some(Box::new(move |out, image| report.write(out, image)));
        Ok(observation)
    }
}

// ── Time limits ──────────────────────────────────────────────────────────────

fn elapsed_ms(started: Instant) -> u64 {
    started.elapsed().as_millis() as u64
}

async fn when<T>(work: Option<impl std::future::Future<Output = T>>) -> Option<T> {
    match work {
        Some(work) => Some(work.await),
        None => None,
    }
}

/// Run a blocking `read` off the async workers. `None` when it has no answer
/// by `deadline`, which says nothing about what it asked.
async fn within<T: Send + 'static>(
    deadline: Instant,
    read: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let left = remaining_budget(deadline)?;
    match tokio::time::timeout(left, tokio::task::spawn_blocking(read)).await {
        Ok(Ok(answer)) => Some(answer),
        Ok(Err(error)) => {
            tracing::warn!("get_window_state probe failed: {error}");
            None
        }
        Err(_) => None,
    }
}

// ── Ownership ────────────────────────────────────────────────────────────────

fn ownership_budget(
    should_capture: bool,
    want_tree: bool,
    timeout_ms: u64,
    capture_timeout_ms: u64,
) -> Duration {
    let budget_ms = match (should_capture, want_tree) {
        (true, _) => capture_timeout_ms,
        (false, true) => timeout_ms,
        (false, false) => timeout_ms.min(capture_timeout_ms),
    };
    Duration::from_millis(budget_ms).min(MAX_OWNERSHIP_TIMEOUT)
}

/// The window, if `pid` owns it. Asked before the walk: macOS hosts every
/// sandboxed app's Open/Save panel in another process, and a walk of the
/// caller's pid would present its menu bar as that panel's contents (#2237).
async fn require_owned_window(
    pid: i32,
    window_id: u32,
    budget: Duration,
) -> Result<OwnedWindow, Refusal> {
    let started = Instant::now();
    let ask = move || {
        let read = move || crate::windows::owned_window(pid, window_id);
        OWNERSHIP.ask((pid, window_id), "cua-window-owner", budget, read)
    };
    let answer = tokio::task::spawn_blocking(ask).await.map_err(|error| {
        Refusal::failed(format!(
            "window ownership lookup for window_id {window_id} failed: {error}"
        ))
    })?;
    match answer {
        Some(Ok(window)) => Ok(window),
        Some(Err(owner)) => {
            let scope = crate::ax::window_scope::scope_from_owner(&owner);
            let refusal = scope.and_then(|scope| window_scope_refusal(pid, window_id, &scope));
            Err(refusal.unwrap_or_else(|| Refusal::failed("window ownership is unknown")))
        }
        None => {
            let waited_ms = elapsed_ms(started);
            tracing::warn!(
                pid,
                window_id,
                waited_ms,
                "window ownership lookup timed out"
            );
            Err(ownership_timeout(pid, window_id, budget, waited_ms))
        }
    }
}

fn ownership_timeout(pid: i32, window_id: u32, budget: Duration, waited_ms: u64) -> Refusal {
    let suggestion = "WindowServer is temporarily busy; retry get_window_state shortly or call \
                      list_windows once it responds.";
    let budget_ms = budget.as_millis() as u64;
    Refusal::other(
        "windowserver_busy",
        format!(
            "window ownership preflight for window_id {window_id} timed out waiting for \
             WindowServer after {budget_ms} ms. {suggestion}"
        ),
        json!({
            "reason": "preflight_timed_out",
            "preflight_timed_out": true,
            "retryable": true,
            "pid": pid,
            "window_id": window_id,
            "budget_ms": budget_ms,
            "preflight_ms": waited_ms,
            "suggestion": suggestion,
            "timings_ms": { "preflight": waited_ms, "total": waited_ms },
        }),
    )
}

/// What WindowServer said about the window after it was read.
#[derive(Debug, Clone, PartialEq)]
enum Lookup {
    Found(WindowDescription),
    Gone,
    Unanswered,
}

impl From<Option<Option<WindowDescription>>> for Lookup {
    fn from(answer: Option<Option<WindowDescription>>) -> Self {
        match answer {
            Some(Some(window)) => Self::Found(window),
            Some(None) => Self::Gone,
            None => Self::Unanswered,
        }
    }
}

/// How the window stopped being `pid`'s during the read, if it did.
///
/// A window that closed after its own tree was walked still has that tree; one
/// that no AX window matched has nothing left to show.
fn lost_window(pid: i32, live: &Lookup, walked: Option<&WindowScope>) -> Option<WindowScope> {
    match live {
        Lookup::Found(window) if window.pid != pid => Some(WindowScope::OwnerPidMismatch {
            owner_pid: window.pid,
            owner_app_name: window.app_name.clone(),
        }),
        Lookup::Gone if matches!(walked, Some(WindowScope::AxUnresolved { .. })) => {
            Some(WindowScope::NotFound)
        }
        _ => walked
            .filter(|scope| {
                !matches!(
                    scope,
                    WindowScope::Matched | WindowScope::AxUnresolved { .. }
                )
            })
            .cloned(),
    }
}

// ── Picture ──────────────────────────────────────────────────────────────────

/// A picture whose size fits the window it shows.
struct WindowCapture {
    image: CapturedImage,
    /// Larger than `image` when ScreenCaptureKit scaled it.
    original: (u32, u32),
    /// The window as it was right after the picture was taken.
    window: WindowDescription,
    scale: f64,
    backend: crate::capture::Backend,
}

#[derive(Debug)]
struct ShotFailure {
    error: PxFrameError,
    timed_out: bool,
}

impl ShotFailure {
    fn unavailable(window_id: u32, CaptureFailure { reason, timed_out }: CaptureFailure) -> Self {
        Self {
            error: PxFrameError::CaptureUnavailable { window_id, reason },
            timed_out,
        }
    }
}

/// Take the picture, and once more if the window changed size meanwhile. A
/// size that still does not fit means the picture shows something else.
fn verified_capture(
    window: &WindowDescription,
    deadline: Instant,
    mut capture: impl FnMut(&WindowDescription) -> Result<CapturedWindow, CaptureFailure>,
) -> Result<WindowCapture, ShotFailure> {
    let window_id = window.window_id;
    let mut shoot = |window: &WindowDescription| {
        let shot =
            capture(window).map_err(|failure| ShotFailure::unavailable(window_id, failure))?;
        let (width, height) = shot.native_size;
        let fits = validate_capture_frame(window_id, &shot.window.bounds, width, height);
        Ok((shot, fits))
    };
    let (mut shot, mut fits) = shoot(window)?;
    if matches!(fits, Err(PxFrameError::FrameMismatch { .. })) {
        if remaining_budget(deadline).is_none() {
            let (width, height) = shot.native_size;
            let bounds = &shot.window.bounds;
            return Err(ShotFailure::unavailable(
                window_id,
                CaptureFailure {
                    reason: format!(
                        "capture deadline expired before retaking mismatched frame \
                         ({width}x{height} vs {:.0}x{:.0} pt)",
                        bounds.width, bounds.height
                    ),
                    timed_out: true,
                },
            ));
        }
        let now = shot.window;
        (shot, fits) = shoot(&now)?;
    }
    let scale = fits.map_err(|error| ShotFailure {
        error,
        timed_out: false,
    })?;
    Ok(WindowCapture {
        image: shot.image,
        original: shot.native_size,
        window: shot.window,
        scale,
        backend: shot.backend,
    })
}

type CaptureTask = tokio::task::JoinHandle<Result<WindowCapture, ShotFailure>>;

/// The capture's result and how long it took, no later than its budget allows.
async fn finish_capture(
    window_id: u32,
    budget: Duration,
    task: CaptureTask,
) -> (Result<WindowCapture, ShotFailure>, u64) {
    let started = Instant::now();
    let (reason, timed_out) = match tokio::time::timeout(budget + CAPTURE_WAIT_GRACE, task).await {
        Ok(Ok(result)) => return (result, elapsed_ms(started)),
        Ok(Err(error)) => (format!("screenshot task failed: {error}"), false),
        Err(_) => {
            let budget_ms = budget.as_millis();
            let reason = format!("window {window_id} capture timed out after {budget_ms} ms");
            (reason, true)
        }
    };
    let failure = ShotFailure::unavailable(window_id, CaptureFailure { reason, timed_out });
    (Err(failure), elapsed_ms(started))
}

/// What a read reports when its image is missing. Only a capture that never
/// came can have timed out.
pub(super) fn frame_failure(error: &PxFrameError, capture_timed_out: bool) -> FrameFailure {
    let code = match error {
        PxFrameError::WindowNotFound { .. } => "px_window_not_found",
        PxFrameError::CaptureUnavailable { .. } => "px_capture_unavailable",
        PxFrameError::FrameMismatch { .. } => "px_frame_mismatch",
    };
    FrameFailure {
        code: code.into(),
        timed_out: capture_timed_out && matches!(error, PxFrameError::CaptureUnavailable { .. }),
        error: super::px_frame::error_structured(error),
        note: Some(format!(
            "Screenshot unavailable ({code}, capture_timed_out={capture_timed_out}); \
             accessibility tree is valid, pixel actions require a fresh screenshot."
        )),
    }
}

impl WindowCapture {
    fn into_frame(self, max_dimension: u32) -> CapturedFrame {
        let bounds = &self.window.bounds;
        CapturedFrame {
            metadata: json!({
                "window_bounds": {
                    "x": bounds.x,
                    "y": bounds.y,
                    "width": bounds.width,
                    "height": bounds.height,
                },
                "screenshot_scale": self.scale,
            }),
            image: self.image,
            original: self.original,
            max_dimension,
            valid: true,
            overlay: None,
        }
    }
}

// ── Tree ─────────────────────────────────────────────────────────────────────

struct Walk {
    tree: TreeWalkResult,
    /// `None` when the walk never returned.
    rows: Option<AxSnapshot>,
    unanswered: Option<String>,
    ms: u64,
}

type WalkTask = tokio::task::JoinHandle<(TreeWalkResult, AxSnapshot)>;

/// Wait for the walk, which stops itself at `timeout_ms` and returns what it
/// has. The limit here only catches an AX call that ignores its own messaging
/// timeout: a launching app is waited on for up to `timeout_ms` before the walk
/// starts (see `ax::launch`), and a newly opted-in Chromium process gets
/// `WEB_CONTENT_WAIT` to build its page tree.
async fn finish_walk(
    pid: i32,
    timeout_ms: u64,
    should_capture: bool,
    task: WalkTask,
) -> Result<Walk, Refusal> {
    let started = Instant::now();
    let backstop = Duration::from_millis(timeout_ms) * 2
        + crate::ax::enablement::WEB_CONTENT_WAIT
        + AX_WALK_BACKSTOP_GRACE;
    match tokio::time::timeout(backstop, task).await {
        Ok(Ok((tree, rows))) => Ok(Walk {
            tree,
            rows: Some(rows),
            unanswered: None,
            ms: elapsed_ms(started),
        }),
        Ok(Err(error)) => Err(Refusal::failed(format!("AX tree walk failed: {error}"))),
        Err(_) => unanswered_walk(pid, timeout_ms, backstop, should_capture),
    }
}

/// A walk that never returned: a refusal, or an empty tree of an app that does
/// not answer when the read still has a screenshot to show.
fn unanswered_walk(
    pid: i32,
    timeout_ms: u64,
    backstop: Duration,
    should_capture: bool,
) -> Result<Walk, Refusal> {
    let message = format!(
        "AX tree walk for pid={pid} did not return within {} s: an \
         accessibility call stopped answering past the {timeout_ms} ms \
         timeout_ms budget. Retry, or act by pixel (x,y) off a \
         screenshot-only get_window_state (include_accessibility_tree:false).",
        backstop.as_secs()
    );
    if !should_capture {
        return Err(Refusal::failed(message));
    }
    let ms = backstop.as_millis() as u64;
    let outcome = WalkOutcome {
        timeout_ms,
        stop: Some(WalkStop::AppUnresponsive),
        nodes_visited: 0,
        nodes_pending: 0,
        elapsed_ms: ms,
    };
    let scope = WindowScope::AxUnresolved {
        ax_window_count: 0,
        ax_windows_error: Some(crate::ax::bindings::kAXErrorCannotComplete),
    };
    Ok(Walk {
        tree: TreeWalkResult::empty(outcome, Some(scope), 0),
        rows: None,
        unanswered: Some(message),
        ms,
    })
}

/// Which rows the read leaves behind. An unresolved window retires the element
/// tokens of the last walk; a screenshot of it stays usable for pixel actions.
fn scoped_snapshot_rows(scope: Option<&WindowScope>, rows: Option<AxSnapshot>) -> Rows<AxSnapshot> {
    if scope.is_none_or(WindowScope::is_matched) {
        rows.into()
    } else {
        Rows::Retire
    }
}

/// The walked rows and the bounds of the window its screenshot shows.
struct AxRows {
    pid: i32,
    walk: TreeWalkResult,
    scope_matched: bool,
    bounds: Option<crate::windows::WindowBounds>,
}

impl NativeTree for AxRows {
    fn rows(&self) -> Box<dyn Iterator<Item = Node<'_>> + '_> {
        let nodes = self.walk.nodes.iter().filter(|_| self.scope_matched);
        Box::new(nodes.map(AXNode::row))
    }

    fn place(
        &mut self,
        rows: &mut Projection<'_>,
        _markdown: &mut String,
        image: Option<FrameSize>,
        _fields: &mut Value,
    ) {
        if !self.scope_matched {
            let nodes = self.walk.nodes.iter();
            rows.total = nodes.filter(|n| n.element_index.is_some()).count();
            rows.observations = None;
        }
        if let (Some(image), Some(bounds)) = (image, &self.bounds) {
            if bounds.width > 0.0 {
                rows.elements = cua_driver_core::element_frame::with_screenshot_frames(
                    std::mem::take(&mut rows.elements),
                    (bounds.x, bounds.y),
                    f64::from(image.delivered.0) / bounds.width,
                );
            }
        }
    }

    fn focused(&self) -> Option<String> {
        focused_element_description(self.pid, &self.walk)
    }
}

/// Describe the app's focused UI element as `[N] Role "title"` when it is one
/// of the indexed rows of this walk. Called only for a `since` read that found
/// no change.
fn focused_element_description(pid: i32, tree: &TreeWalkResult) -> Option<String> {
    let focused = crate::ax::bindings::focused_element_of_pid(pid)?;
    let node = tree
        .nodes
        .iter()
        .find(|node| node.element_index.is_some() && node.element.as_ref() == Some(&focused))?;
    let label = node
        .title
        .as_deref()
        .or(node.description.as_deref())
        .or(node.identifier.as_deref())
        .map(|label| format!(" \"{label}\""))
        .unwrap_or_default();
    Some(format!("[{}] {}{label}", node.element_index?, node.role))
}

/// Turn an unresolvable window scope into a structured refusal, or `None` when
/// the scope is one the caller can still be served (issue #2237).
///
/// Refusing is the point: the pre-fix behaviour returned the app's menu bar
/// under the requested `window_id`, which reads as a healthy snapshot and gets
/// clicked by `element_index`. Both refusals name the exact retry, matching the
/// remedy-in-the-refusal shape the rest of the driver uses.
///
/// The owner pid is REPORTED, not followed: `snapshots`, the element-token
/// registry and snapshot-owned screenshot transform are keyed on the caller-supplied pid, so
/// walking under `owner_pid` while echoing the requested pid would hand back
/// indices the caller replays against the wrong key. One retry with the named
/// pid is correct and cheap.
fn window_scope_refusal(pid: i32, window_id: u32, scope: &WindowScope) -> Option<Refusal> {
    match scope {
        // Resolved, or resolvable-as-degraded — the caller gets a response.
        WindowScope::Matched | WindowScope::AxUnresolved { .. } => None,
        WindowScope::NotFound => {
            // PID existence is a point-in-time observation, not proof of app identity.
            let alive = super::process_exists(pid);
            let suggestion = if alive {
                format!("Call list_windows with pid={pid} for current window_ids.")
            } else {
                format!(
                    "No process was found for pid {pid}. Call list_windows without the old pid \
                     and select the app's current pid and window_id."
                )
            };
            Some(Refusal::other(
                "window_id_not_found",
                format!(
                    "window_id {window_id} is not a live window (closed, or the id is stale). \
                     Refusing to return another window's accessibility tree. {suggestion}"
                ),
                json!({
                    "pid": pid,
                    "window_id": window_id,
                    "stale_pid_alive": alive,
                    "suggestion": suggestion,
                }),
            ))
        }
        WindowScope::OwnerPidMismatch {
            owner_pid,
            owner_app_name,
        } => Some(Refusal::other(
            "window_owner_pid_mismatch",
            format!(
                "window_id {window_id} is owned by pid {owner_pid} (\"{owner_app_name}\"), \
                 not pid {pid}. macOS hosts a sandboxed app's Open/Save panel \
                 out-of-process, so the panel's CGWindowID belongs to the panel service \
                 rather than the app that opened it. Refusing to return pid {pid}'s \
                 accessibility tree for it. Re-call get_window_state with pid={owner_pid} \
                 and the same window_id."
            ),
            json!({
                "pid": pid,
                "window_id": window_id,
                "owner_pid": owner_pid,
                "owner_app_name": owner_app_name,
                "suggestion": format!(
                    "window_id {window_id} is owned by pid {owner_pid}, not pid {pid} \
                     (macOS hosts sandboxed Open/Save panels out-of-process). Re-call \
                     get_window_state with pid={owner_pid} and the same window_id."
                )
            }),
        )),
    }
}

// ── Degradation ──────────────────────────────────────────────────────────────

/// Which degradation rung a snapshot lands on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Degradation {
    /// Clean snapshot — no `degraded` field is emitted.
    None,
    /// A walk ran and produced no actionable elements.
    AxTreeEmpty,
    /// The requested window is live and owned by this pid, but no AXWindow
    /// claims its CGWindowID, so the walk deliberately covered nothing.
    AxWindowUnresolved {
        ax_window_count: usize,
        ax_windows_error: Option<crate::ax::bindings::AXError>,
    },
    /// The window scope is unresolved because the app is still launching and
    /// did not answer accessibility within the caller's budget.
    AxAppLaunching,
    /// The app stopped answering accessibility requests (its main thread is
    /// blocked), before or during the walk. Outranks the window-scope rungs:
    /// an unresolved window is then a symptom, not the cause (#9253).
    AppUnresponsive,
    /// The session's screen is locked (screen saver, display sleep or a
    /// lock). macOS then reports no AXWindows for any app, so an empty or
    /// unresolved tree has this cause rather than the app's own state.
    ScreenLocked,
}

impl Degradation {
    /// Say what is missing and what to do instead. An empty tree leaves no
    /// element to address, so the next move is a pixel action, which works in
    /// the background too.
    fn explain(
        self,
        fields: &mut Value,
        pid: i32,
        window_id: u32,
        timeout_ms: u64,
        host: Option<u32>,
    ) {
        match self {
            Self::None => return,
            Self::ScreenLocked => {
                fields["degraded_reason"] = json!(format!(
                    "screen_locked: window_id {window_id} has no accessibility tree because {}.",
                    SCREEN_LOCKED_HINT
                ));
                fields["escalation"] = json!({
                    "recommended": "wait_for_unlock",
                    "reason": "observation-only while the screen is locked: no delivery \
                               mode can reach the app, and foreground input would go to \
                               the lock screen. Re-snapshot after the Mac is woken and \
                               unlocked."
                });
            }
            Self::AxTreeEmpty => {
                fields["degraded_reason"] = json!(
                    "ax_tree_empty: the AX walk returned no actionable elements. The \
                     window may be a non-AX surface (canvas/WebGL/custom-drawn) or its \
                     accessibility tree was not ready (Chromium/Electron require an \
                     AX-enable + settle). Do not treat element data as authoritative — \
                     re-snapshot if the app just launched, otherwise switch to the \
                     visual path."
                );
                fields["escalation"] = json!({
                    "recommended": "px",
                    "reason": "non-AX surface — act by pixel (x,y) off the screenshot \
                               in this response (an element px action)."
                });
            }
            Self::AppUnresponsive => {
                fields["degraded_reason"] =
                    json!(crate::ax::responsiveness::unresponsive_reason(pid));
                fields["escalation"] = json!({
                    "recommended": "wait",
                    "reason": "the app's main thread is not answering, so no delivery mode \
                               can reach it: background and foreground input both fail \
                               until it recovers. Re-snapshot in a moment; the screenshot \
                               in this response is still the requested window."
                });
            }
            Self::AxAppLaunching => {
                fields["degraded_reason"] = json!(format!(
                    "ax_app_launching: window_id {window_id} exists and is owned by pid \
                     {pid}, but that app has not finished launching and did not answer \
                     accessibility within the {timeout_ms} ms timeout_ms budget. The tree is \
                     returned EMPTY because the window's accessibility surface is not \
                     available yet."
                ));
                fields["escalation"] = json!({
                    "recommended": "foreground",
                    "reason": "observation-only until the app finishes launching: re-snapshot \
                               in a moment or with a larger timeout_ms. Background input \
                               (including px) is refused while the window's AX surface is \
                               unresolved; act with delivery_mode:\"foreground\" only if \
                               you cannot wait."
                });
            }
            Self::AxWindowUnresolved {
                ax_window_count,
                ax_windows_error,
            } => {
                fields["degraded_reason"] = json!(ax_window_unresolved_reason(
                    window_id,
                    pid,
                    ax_window_count,
                    ax_windows_error,
                    host,
                ));
                fields["escalation"] = json!({
                    "recommended": "foreground",
                    "reason": ax_window_unresolved_escalation(host),
                });
                if let Some(host) = host {
                    fields["ax_host_window_id"] = json!(host);
                }
            }
        }
        fields["degraded"] = json!(true);
    }
}

/// Name the locked screen as the cause of an empty or unresolved tree.
/// `locked` is only probed when the walk already degraded.
fn explain_locked_screen(degradation: Degradation, locked: bool) -> Degradation {
    if locked && degradation != Degradation::None {
        Degradation::ScreenLocked
    } else {
        degradation
    }
}

/// Decide the degradation rung of a walked tree. The unresolved-scope rung
/// outranks the generic empty-tree rung because it explains *why* the tree is
/// empty.
fn degradation_for(
    element_count: usize,
    scope: Option<&WindowScope>,
    walk_stop: Option<WalkStop>,
) -> Degradation {
    if walk_stop == Some(WalkStop::AppUnresponsive) {
        return Degradation::AppUnresponsive;
    }
    let app_lookup_timed_out = walk_stop == Some(WalkStop::AppLookupTimeout);
    if let Some(WindowScope::AxUnresolved {
        ax_window_count,
        ax_windows_error,
    }) = scope
    {
        if app_lookup_timed_out {
            return Degradation::AxAppLaunching;
        }
        return Degradation::AxWindowUnresolved {
            ax_window_count: *ax_window_count,
            ax_windows_error: *ax_windows_error,
        };
    }
    if element_count == 0 {
        return Degradation::AxTreeEmpty;
    }
    Degradation::None
}

fn ax_window_unresolved_reason(
    window_id: u32,
    pid: i32,
    ax_window_count: usize,
    ax_windows_error: Option<crate::ax::bindings::AXError>,
    host_window_id: Option<u32>,
) -> String {
    let evidence = match ax_windows_error {
        Some(error) => format!(
            "reading that pid's AXWindows failed with AXError {error} ({})",
            crate::ax::bindings::ax_error_name(error)
        ),
        None => format!(
            "none of the {ax_window_count} AXWindow element(s) under that pid reports this \
             CGWindowID"
        ),
    };
    let unresolved = format!(
        "ax_window_unresolved: window_id {window_id} exists and is owned by pid {pid}, but \
         {evidence}. The tree is returned EMPTY on purpose: the accessibility elements \
         reachable under this pid belong to other surfaces (the menu bar, other windows), \
         not to the requested window, so presenting them would misground the next action."
    );
    match host_window_id {
        Some(host) => format!(
            "{unresolved} This window is a popup of the app whose elements are in the tree \
             of window_id {host} (ax_host_window_id): call get_window_state with window_id \
             {host} and act on the popup's items by element_token."
        ),
        None => unresolved,
    }
}

/// The `escalation.reason` of an unresolved window, naming the window whose
/// tree holds it when the window is one of the app's own popups.
fn ax_window_unresolved_escalation(host_window_id: Option<u32>) -> String {
    let refused = "observation-only: the screenshot in this response IS the requested \
                   window, but background input (including px) is refused while its AX \
                   surface is unresolved — events could reach a same-process sibling window.";
    match host_window_id {
        Some(host) => format!(
            "{refused} Its elements are in window_id {host}'s tree: snapshot that window and \
             act by element_token, or act with delivery_mode:\"foreground\"."
        ),
        None => format!(
            "{refused} Re-snapshot after the app settles, or act with \
             delivery_mode:\"foreground\"."
        ),
    }
}

// ── Background input ─────────────────────────────────────────────────────────

/// Whether the screen is locked, asked only when a tree came back degraded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lock {
    NotAsked,
    Unanswered,
    Locked,
    Unlocked,
}

impl From<Option<bool>> for Lock {
    fn from(locked: Option<bool>) -> Self {
        match locked {
            None => Self::Unanswered,
            Some(true) => Self::Locked,
            Some(false) => Self::Unlocked,
        }
    }
}

enum Settled {
    Facts(BackgroundTargetFacts),
    /// A system call did not answer, so nothing can be reported.
    Unknown,
    Probe(WindowDescription),
}

/// The facts this read already settled, without asking the app again.
fn settled_background_facts(
    live: &Lookup,
    locked: Lock,
    scope: Option<&WindowScope>,
    walk_stop: Option<WalkStop>,
) -> Settled {
    let facts = |window_server, screen_locked, app_unresponsive| {
        Settled::Facts(BackgroundTargetFacts {
            window_server,
            ax_window_present: false,
            target_minimized: None,
            app_hidden: None,
            competing_keyboard_destinations: 0,
            element: ElementAncestry::NotAddressed,
            screen_locked,
            locked_on_screen_siblings: None,
            app_unresponsive,
        })
    };
    let window = match live {
        Lookup::Unanswered => return Settled::Unknown,
        Lookup::Gone => return facts(WindowServerOwnership::NotFound, false, false),
        Lookup::Found(window) => window,
    };
    let unresponsive = walk_stop == Some(WalkStop::AppUnresponsive);
    match locked {
        Lock::Unanswered => Settled::Unknown,
        Lock::Locked => facts(WindowServerOwnership::SamePid, true, false),
        _ if unresponsive || matches!(scope, Some(WindowScope::AxUnresolved { .. })) => {
            facts(WindowServerOwnership::SamePid, false, unresponsive)
        }
        _ => Settled::Probe(window.clone()),
    }
}

/// The facts that gate every background action, or `None` if they were not
/// complete by `deadline`.
fn probe_background_facts(
    pid: i32,
    window: WindowDescription,
    action: BackgroundAction,
    deadline: Instant,
) -> Option<BackgroundTargetFacts> {
    let gathered = crate::ax::exact_target::gather_background_facts_within(
        pid,
        window.window_id,
        None,
        action != BackgroundAction::ExactWindowKeys,
        false,
        Some(window),
        Some(deadline),
        None,
        None,
    );
    let timed_out = gathered.lock_probe_timed_out
        || gathered.ipc_stop == Some(crate::ax::responsiveness::AxIpcStop::Timeout);
    (!timed_out).then_some(gathered.facts)
}

// ── Notes about hidden and unfinished content ────────────────────────────────

/// Chromium stops painting and stops updating its accessibility tree while its
/// window is not visible, which includes sitting on another Space (CUA-1351,
/// cdb-v2-40: a click delivered off-Space only showed once the Space was shown).
/// Other apps that draw with their own renderer stop painting too; their
/// accessibility tree is the better signal but can lag as well (an Electron
/// app throttles it like Chromium). AppKit windows keep drawing, so they get
/// no note.
fn off_space_staleness_note(chromium: bool, own_renderer: bool) -> Option<&'static str> {
    if chromium {
        return Some(
            "This browser window is on another Space. Chromium pauses painting and \
             accessibility updates while its window is not visible, so this screenshot \
             and tree can show an older state. Actions are still delivered: confirm \
             their effect after the window is shown, not from this read.",
        );
    }
    own_renderer.then_some(
        "This window is on another Space and its app bundles a renderer that can pause \
         painting while hidden, so this screenshot may show an older state; the \
         accessibility tree is the better \
         signal but can lag too, so confirm an action's effect in a later read or after \
         the window is shown.",
    )
}

/// A Chromium or Electron app that accepted the accessibility opt-in but has
/// not built its page tree yet shows browser chrome only. A freshly launched
/// Chrome can take over a minute (#7698).
const WEB_CONTENT_PENDING_NOTE: &str =
    "This app has not exposed its page content to accessibility yet, so the tree \
     holds browser chrome only (toolbar, address bar, menus). The driver asked it \
     to build the page tree and checks again on every read; a freshly launched \
     browser can take over a minute. To get page content at once, relaunch the \
     app with --force-renderer-accessibility.";

/// Bundled frameworks of apps that draw with their own renderer, which can stop
/// painting while the window is not visible: ANGLE (Chromium-based apps,
/// WeChat), Electron, CEF and Qt.
const OWN_RENDERER_FRAMEWORKS: &[&str] = &[
    "Chromium Embedded Framework.framework",
    "Electron Framework.framework",
    "QtGui.framework",
    "libEGL.dylib",
];

fn bundles_own_renderer<'a>(frameworks: impl IntoIterator<Item = &'a str>) -> bool {
    frameworks
        .into_iter()
        .any(|name| OWN_RENDERER_FRAMEWORKS.contains(&name))
}

fn own_renderer_app(pid: i32) -> bool {
    let Some(bundle) = crate::apps::bundle_path_for_pid(pid) else {
        return false;
    };
    let Ok(entries) = std::fs::read_dir(bundle.join("Contents/Frameworks")) else {
        return false;
    };
    let names: Vec<String> = entries
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    bundles_own_renderer(names.iter().map(String::as_str))
}

fn chromium_browser_window(pid: i32) -> bool {
    let identity = format!(
        "{} {}",
        crate::apps::get_app_name_for_pid(pid).unwrap_or_default(),
        crate::apps::bundle_id_for_pid(pid).unwrap_or_default()
    )
    .to_ascii_lowercase();
    identity
        .split(|ch: char| !ch.is_ascii_alphanumeric())
        .any(|token| {
            matches!(
                token,
                "chrome"
                    | "chromium"
                    | "brave"
                    | "edge"
                    | "vivaldi"
                    | "opera"
                    | "arc"
                    | "thorium"
                    | "iridium"
                    | "yandex"
                    | "helium"
            )
        })
}

// ── Report ───────────────────────────────────────────────────────────────────

/// The fields that wait for the image: what input it can ground, and how long
/// the whole read took.
struct ReadReport {
    pid: i32,
    window_id: u32,
    call_started: Instant,
    preflight_ms: u64,
    ax_launch_wait_ms: u64,
    ax_walk_ms: u64,
    /// `None` when no screenshot was asked for.
    capture_ms: Option<u64>,
    capture_backend: Option<&'static str>,
    capture_timed_out: bool,
    background: Option<(BackgroundTargetFacts, BackgroundAction)>,
}

impl ReadReport {
    fn write(self, fields: &mut Value, delivered: Delivered) {
        let Self { pid, window_id, .. } = self;
        if let Some((facts, keyboard_action)) = &self.background {
            fields["background_input"] = background_input_capability_report(
                ExactWindowTarget { pid, window_id },
                facts,
                *keyboard_action,
                Some(delivered.image.is_some()),
            );
        }
        let total_ms = elapsed_ms(self.call_started);
        let timings = json!({
            "preflight": self.preflight_ms,
            "ax_launch_wait": self.ax_launch_wait_ms,
            "ax_walk": self.ax_walk_ms,
            "capture_total": self.capture_ms.unwrap_or(0),
            "encode": delivered.encode.as_millis() as u64,
            "total": total_ms,
        });
        if total_ms > SLOW_WINDOW_STATE_LOG_MS {
            tracing::warn!(
                pid,
                window_id,
                capture_backend = self.capture_backend,
                capture_timed_out = self.capture_timed_out,
                timings_ms = %timings,
                "slow get_window_state"
            );
        }
        fields["timings_ms"] = timings;
        if let Some(backend) = self.capture_backend {
            fields["capture_backend"] = json!(backend);
        }
        if self.capture_ms.is_some() {
            fields["capture_timed_out"] = json!(self.capture_timed_out);
        }
    }
}

#[cfg(test)]
#[path = "get_window_state_tests.rs"]
mod tests;
