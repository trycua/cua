// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `get_window_state`. The tree and the pixels are read beside each other from
//! a window the OS vouched for, each within its own deadline, so that neither
//! waits for the other. Everything after that is a function of what they gave.

use super::{image_content, register};
use crate::{
    background_input::{BackgroundAction, BackgroundTargetFacts},
    capture_runtime::CaptureTarget,
    command::Call,
    desktop_state::spawn_blocking,
    image_utils::{capped_dimensions, ScreenshotEncoding},
    observations::{FrameUpdate, Rows, SnapshotUpdate, WindowGeometry},
    os::{
        backing_scale, Effect, Extent, Os, OsCapabilities, PidWindow, RawTree, Refusal,
        RefusalCode, ShotAttempt, ShotRead, ShotRequest, TreeSource, TreeWalk, WindowFacts,
        WindowShot, WindowTarget, FRAME_MISMATCH,
    },
    protocol::Content,
    tool_schema,
    walk_budget::cold_start,
    walk_defaults::WalkDefaults,
    window_state_view::{ViewKey, ViewOptions},
    window_target::{describe_candidates, resolve_pid_window_target, PidWindowTargetResolution},
    wire::{self, Shortfall, Timings},
};
use std::{
    sync::{Arc, LazyLock},
    time::{Duration, Instant},
};
use tokio::sync::Semaphore;

/// For the window system to say whose the window is.
const VERIFY_LIMIT: Duration = Duration::from_millis(tool_schema::CAPTURE_TIMEOUT_MS_DEFAULT);
/// For everything that is asked of the window once it was read. None of it is
/// worth more: the answer leaves out what does not come.
const AFTER_LIMIT: Duration = Duration::from_millis(500);
/// For a capture whose deadline passed to return and say so itself.
const SHOT_GRACE: Duration = Duration::from_millis(250);

/// The largest window image a model reads without scaling it down first. The
/// Anthropic API shrinks any image above about 1.15 megapixels, so the pixels
/// a model counted in a larger one were not the pixels a click takes: each
/// landed a uniform 0.94x short.
const MODEL_PIXELS: u64 = 1_150_000;

pub struct WindowRead {
    pub(crate) crop: Option<crate::region::Crop>,
    pub call: Call,
    pub pid: u32,
    pub window_id: Option<u64>,
    /// The caller's own limit on the tree walk.
    pub timeout_ms: Option<u64>,
    pub capture_timeout: Duration,
    pub screenshot_out_file: Option<String>,
    pub should_capture: bool,
    pub max_image_dimension: Option<u32>,
    pub encoding: ScreenshotEncoding,
    pub defaults: WalkDefaults,
    pub(crate) view: WindowView,
}

pub(crate) struct WindowView {
    pub options: ViewOptions,
    pub key: ViewKey,
    pub observation_only: bool,
    pub display_only: bool,
}

impl WindowRead {
    fn walk(&self, timeout_ms: u64) -> TreeWalk {
        let ViewKey {
            query,
            max_elements,
            max_depth,
        } = self.view.key.clone();
        // A search, a check the driver makes for itself and a full read look
        // at every row. An ordinary read lists those a person could see.
        let searches = query.as_deref().is_some_and(|q| !q.trim().is_empty());
        TreeWalk {
            query,
            max_elements,
            max_depth,
            timeout_ms,
            every_row: self.view.observation_only || self.view.options.full_output || searches,
        }
    }

    fn image_cap<B: Os>(&self, os: &B) -> u32 {
        self.max_image_dimension
            .unwrap_or_else(|| os.image_limits(self.call.session()).window)
    }
}

/// A native call that no longer has a caller still holds its thread. Past
/// this many of them a read waits for one to return, within its own limit.
static NATIVE_READS: LazyLock<Arc<Semaphore>> = LazyLock::new(|| Arc::new(Semaphore::new(32)));

/// Run `read` off the runtime and wait at most `limit` for it. One that has
/// not started by then never does: a cold DLL load can hold up the thread
/// itself. `None` when the time ran out.
async fn within<T: Send + 'static>(
    limit: Duration,
    read: impl FnOnce() -> T + Send + 'static,
) -> Result<Option<T>, Refusal> {
    let deadline = tokio::time::Instant::now() + limit;
    let started = async {
        let permit = NATIVE_READS.clone().acquire_owned().await;
        spawn_blocking(move || {
            let _permit = permit;
            (tokio::time::Instant::now() < deadline).then(read)
        })
        .await
    };
    match tokio::time::timeout_at(deadline, started).await {
        Ok(read) => read.map_err(Refusal::task),
        Err(_) => Ok(None),
    }
}

/// A backend and the window it vouched for, for the steps of one read.
struct Seen<B: Os> {
    target: WindowTarget,
    os: B,
    window: Arc<B::Window>,
}

impl<B: Os> Clone for Seen<B> {
    fn clone(&self) -> Self {
        let (os, window) = (self.os.clone(), self.window.clone());
        Self {
            os,
            window,
            target: self.target,
        }
    }
}

impl<B: Os> Seen<B> {
    async fn ask<T: Send + 'static>(
        &self,
        limit: Duration,
        question: impl FnOnce(&B, &B::Window) -> T + Send + 'static,
    ) -> Result<Option<T>, Refusal> {
        let Self { os, window, .. } = self.clone();
        within(limit, move || question(&os, &window)).await
    }
}

/// The window a call that names only a process means.
fn chosen(pid: u32, found: PidWindow) -> Result<u64, Refusal> {
    let refusal = match found {
        PidWindow::InUse(window) => return Ok(window.0),
        PidWindow::Listed { windows, note } => match resolve_pid_window_target(windows) {
            // Read even off-screen, as `list_windows` shows it.
            PidWindowTargetResolution::Resolved(window) => return Ok(window.window_id),
            PidWindowTargetResolution::Ambiguous(windows) => Refusal::new(
                RefusalCode::AmbiguousWindowTarget,
                format!(
                    "pid {pid} has several windows and none is known to be in use: {}",
                    describe_candidates(&windows)
                ),
            ),
            PidWindowTargetResolution::NotFound => {
                let note = note.map(|note| format!(" ({note})")).unwrap_or_default();
                Refusal::new(
                    RefusalCode::WindowNotFound,
                    format!("pid {pid} has no window{note}"),
                )
            }
        },
    };
    Err(refusal.target(pid, None))
}

async fn verify<B: Os>(os: &B, read: &WindowRead) -> Result<Seen<B>, Refusal> {
    let pid = read.pid;
    let window = match read.window_id {
        Some(window) => window,
        None => {
            let resolve = B::TARGETS.and_then(|targets| targets.read).ok_or_else(|| {
                Refusal::new(RefusalCode::InvalidArguments, "window_id is required")
            })?;
            let found = spawn_blocking(move || resolve(pid)).await;
            chosen(pid, found.map_err(Refusal::task)?)?
        }
    };
    let target = WindowTarget::new(pid, window);
    let native = os.clone();
    let verified = within(VERIFY_LIMIT, move || native.verify_window(target)).await?;
    let window = verified
        .unwrap_or_else(|| {
            let ms = VERIFY_LIMIT.as_millis();
            let detail = format!("the window system did not answer within {ms} ms");
            Err(Refusal::new(RefusalCode::AppUnresponsive, detail).reason(wire::TIMED_OUT))
        })
        .map_err(|refusal| refusal.target(pid, window))?;
    Ok(Seen {
        target,
        os: os.clone(),
        window: Arc::new(window),
    })
}

/// The budget of a walk, and whether it is the window's first. An app may
/// build its tree only once it is asked, so the first walk gets longer.
#[derive(Clone, Copy)]
struct Budget {
    timeout_ms: u64,
    /// The process instance whose first walk this is, and whether it is
    /// Chromium. `None` where apps build no tree on demand, or have.
    cold: Option<(u64, bool)>,
}

async fn budget<B: Os>(seen: &Seen<B>, read: &WindowRead) -> Budget {
    let WindowTarget { pid, window } = seen.target;
    let instance = (B::PROBES.process_instance)(&seen.window);
    let cold = instance.filter(|_| {
        let mut warm = seen.os.snapshots().first_reads();
        read.view.options.tree_read && !warm.is_warm(pid.0, window.0, instance)
    });
    let chromium = match cold {
        Some(_) => seen.ask(VERIFY_LIMIT, |_, window| (B::PROBES.web_renderer)(window)),
        None => {
            let timeout_ms = read.defaults.resolve_timeout(read.timeout_ms, None);
            return Budget {
                timeout_ms,
                cold: None,
            };
        }
    };
    let chromium = matches!(chromium.await, Ok(Some(true)));
    Budget {
        timeout_ms: cold_start::resolve_walk_timeout_ms(
            read.defaults,
            read.timeout_ms,
            true,
            chromium,
        ),
        cold: cold.map(|instance| (instance, chromium)),
    }
}

/// How long to wait for a walk that has `timeout` for itself. It returns what
/// it has by then, unless one native call never comes back. One that waits for
/// an app which is launching, and then for its page, needs that much more.
fn walk_limit(os: OsCapabilities, timeout: Duration) -> Duration {
    if os.walks_wait_for_apps {
        timeout * 2 + Duration::from_secs(9)
    } else {
        timeout + Duration::from_millis(500)
    }
}

/// A walk that ran, with what the read made of it.
pub(crate) struct Walked<S> {
    pub tree: RawTree<S>,
    /// Whether the rows are known to be of the window.
    pub bound: bool,
    pub shortfall: Option<Shortfall>,
    /// How long the walk was waited for, if it never returned.
    pub unanswered: Option<Duration>,
}

async fn walk<B: Os>(
    seen: &Seen<B>,
    read: &WindowRead,
    budget: Budget,
) -> Result<Option<(RawTree<B::Snapshot>, Option<Duration>)>, Refusal> {
    if !read.view.options.tree_read {
        return Ok(None);
    }
    let walk = read.walk(budget.timeout_ms);
    let limit = walk_limit(seen.os.capabilities(), walk.timeout());
    let answer = seen.ask(limit, move |os, window| os.walk_tree(window, &walk));
    Ok(Some(match answer.await? {
        Some(tree) => (tree, None),
        None => {
            let window = seen.target.window.0;
            let tree = wire::silent_tree(B::PLATFORM, window, budget.timeout_ms, limit);
            (tree, Some(limit))
        }
    }))
}

/// Remember that a window had its longer first walk, unless this one was cut
/// short by a budget the caller chose.
fn mark_warm<B: Os>(
    seen: &Seen<B>,
    read: &WindowRead,
    budget: Budget,
    tree: &RawTree<B::Snapshot>,
) {
    let Some((instance, chromium)) = budget.cold else {
        return;
    };
    let published = tree.snapshot.is_some() && !read.view.observation_only;
    if cold_start::should_mark_warm(
        published,
        tree.walk.truncated(),
        tree.walk.reason(),
        budget.timeout_ms,
        cold_start::cold_start_budget_ms(chromium),
    ) {
        let WindowTarget { pid, window } = seen.target;
        let mut first_reads = seen.os.snapshots().first_reads();
        first_reads.mark_warm(pid.0, window.0, Some(instance));
    }
}

/// A window measured in points and its image in pixels have to agree on a
/// scale.
fn matched(points: bool, shot: WindowShot) -> Result<WindowShot, Refusal> {
    if let (true, Extent::At(frame)) = (points, &shot.extent) {
        let [_, _, w, h] = frame.sides();
        backing_scale((w, h), shot.pixels.native)?;
    }
    Ok(shot)
}

/// Capture the window, and once more when it changed size meanwhile. Any
/// other failure would only repeat itself.
fn take<B: Os>(
    os: &B,
    window: &B::Window,
    request: ShotRequest,
    recorded: &std::sync::Mutex<Vec<ShotAttempt>>,
) -> ShotRead {
    let points = os.capabilities().points;
    let capture = |retake: bool| {
        let mut record = |mut attempt: ShotAttempt| {
            if retake {
                attempt.retake = true;
            }
            recorded
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(attempt);
        };
        let mut read = os.capture_window_recording(window, request, &mut record);
        if retake {
            read.attempts
                .iter_mut()
                .for_each(|attempt| attempt.retake = true);
        }
        ShotRead {
            shot: read.shot.and_then(|shot| matched(points, shot)),
            attempts: read.attempts,
        }
    };
    let first = capture(false);
    let resized = |refusal: &Refusal| {
        let fault = refusal.fault();
        fault.is_some_and(|fault| fault.reason == Some(FRAME_MISMATCH))
    };
    if !first.shot.as_ref().is_err_and(resized) || Instant::now() >= request.deadline {
        return first;
    }
    let mut again = capture(true);
    again.attempts.splice(0..0, first.attempts);
    again
}

async fn shoot<B: Os>(seen: &Seen<B>, read: &WindowRead) -> Option<(ShotRead, Duration)> {
    if !read.should_capture {
        return None;
    }
    let started = Instant::now();
    let limit = read.capture_timeout;
    let request = ShotRequest {
        cap: if read.crop.is_some() {
            0
        } else {
            read.image_cap(&seen.os)
        },
        deadline: started + limit,
        image_only: !read.view.options.tree_read,
    };
    let attempts = Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded = Arc::clone(&attempts);
    let taken = seen.ask(limit + SHOT_GRACE, move |os, window| {
        take(os, window, request, &recorded)
    });
    let shot = match taken.await {
        Ok(Some(shot)) => shot,
        Ok(None) => {
            let detail = format!("the capture did not end within {} ms", limit.as_millis());
            let refusal = Refusal::new(RefusalCode::CaptureUnavailable, detail);
            ShotRead {
                shot: Err(refusal.reason(wire::TIMED_OUT)),
                attempts: attempts.lock().unwrap_or_else(|e| e.into_inner()).clone(),
            }
        }
        Err(refusal) => ShotRead {
            shot: Err(refusal),
            attempts: attempts.lock().unwrap_or_else(|e| e.into_inner()).clone(),
        },
    };
    Some((shot, started.elapsed()))
}

/// What only a read that has both halves can say.
pub(super) struct Observed<S> {
    pub window: WindowTarget,
    pub walked: Option<Walked<S>>,
    pub shot: Option<ShotRead>,
    pub facts: Option<WindowFacts>,
    pub background: Option<(BackgroundTargetFacts, BackgroundAction)>,
    pub timings: Timings,
}

pub(crate) async fn window<B: Os>(os: &B, read: WindowRead) -> Result<WindowObservation, Refusal> {
    let observed = observe(os, &read).await?;
    let os = os.clone();
    let done = spawn_blocking(move || finish(&os, read, observed)).await;
    done.map_err(Refusal::task)?
}

async fn observe<B: Os>(os: &B, read: &WindowRead) -> Result<Observed<B::Snapshot>, Refusal> {
    let started = Instant::now();
    let seen = verify(os, read).await?;
    let window = seen.target;
    let preflight = started.elapsed();
    let budget = budget(&seen, read).await;
    let walk = async {
        let started = Instant::now();
        let tree = walk(&seen, read, budget).await;
        (tree, started.elapsed())
    };
    let ((tree, walk_time), shot) = tokio::join!(walk, shoot(&seen, read));
    let tree = tree?;
    let (shot, capture) = shot.unzip();

    let after = Instant::now() + AFTER_LIMIT;
    let left = || after.saturating_duration_since(Instant::now());
    // The window can close, or go to another process, while it is read.
    let facts = seen.ask(left(), |os, window| os.window_facts(window));
    let facts = facts.await?.transpose();
    let facts = facts.map_err(|refusal| refusal.target(window.pid.0, window.window.0))?;
    let revalidation = AFTER_LIMIT.saturating_sub(left());

    let walked = match tree {
        None => None,
        Some((mut tree, unanswered)) => {
            // The driver's own checks never take a missing row as proof where
            // one can be missing only because it is scrolled away.
            tree.complete &= !(os.capabilities().hides_scrolled_rows && read.view.observation_only);
            mark_warm(&seen, read, budget, &tree);
            let cold = budget.cold.is_some();
            let bound = tree.snapshot.is_some();
            let mut shortfall = Shortfall::of(&tree, bound, cold, os.capabilities());
            if shortfall.is_some() {
                let locked = seen.ask(left(), |os, _| os.screen_locked()).await?;
                if locked == Some(true) {
                    shortfall = Some(Shortfall::screen_locked());
                }
            }
            if let (Some(probe), Some(shortfall)) = (
                B::PROBES.host,
                shortfall.as_mut().filter(|s| s.is_unresolved()),
            ) {
                let host = seen.ask(left(), move |_, window| probe(window));
                if let Some(host) = host.await?.flatten() {
                    shortfall.held_by(host);
                }
            }
            Some(Walked {
                tree,
                bound,
                shortfall,
                unanswered,
            })
        }
    };
    // A preview grounds no input, and polls several times a second.
    let view = &read.view;
    let degraded = walked.as_ref().is_some_and(|w| w.shortfall.is_some());
    let inspect = !view.display_only
        && (view.observation_only || view.options.retains_background_input(degraded));
    let background = match B::PROBES.background.filter(|_| inspect) {
        Some(probe) => seen
            .ask(left(), move |_, window| probe(window, after))
            .await?
            .flatten(),
        None => None,
    };
    let launch_wait = walked.as_ref().map_or(Duration::ZERO, |w| w.launch_wait());
    Ok(Observed {
        window,
        walked,
        shot,
        facts,
        background,
        timings: Timings {
            started,
            preflight,
            revalidation,
            launch_wait,
            walk: walk_time.saturating_sub(launch_wait),
            capture: capture.unwrap_or_default(),
        },
    })
}

impl<S> Walked<S> {
    fn launch_wait(&self) -> Duration {
        match self.tree.source {
            TreeSource::App { launch_wait, .. } => launch_wait,
            _ => Duration::ZERO,
        }
    }
}

/// The size of an image as delivered and as captured.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ImageSize {
    pub delivered: (u32, u32),
    pub original: (u32, u32),
}

/// An encoded image, written to a file or held as a content part.
pub(crate) struct WindowImage {
    pub region: Option<crate::region::Region>,
    pub size: ImageSize,
    pub encoding: ScreenshotEncoding,
    pub content: Option<Content>,
    pub file: Option<String>,
    pub capture_id: Option<String>,
    pub extent: Extent,
    pub composited: bool,
    pub overlay: Option<cua_driver_contract::AgentOverlayCapture>,
}

/// The one long edge an image is resized to: `cap`, lowered when the image it
/// gives would still hold more than `pixels`. It comes from the raw size, so
/// the delivered image always fits.
fn long_edge((w, h): (u32, u32), cap: u32, pixels: u64) -> u32 {
    let fits = |edge: u32| {
        let (w, h) = capped_dimensions(w, h, edge);
        u64::from(w) * u64::from(h) <= pixels
    };
    if fits(cap) {
        return cap;
    }
    let area = f64::from(w) * f64::from(h);
    let exact = f64::from(w.max(h)) * (pixels as f64 / area).sqrt();
    // The resizer rounds both sides.
    let mut edge = exact.floor() as u32;
    while edge > 1 && !fits(edge) {
        edge -= 1;
    }
    edge
}

/// Encode, register and save the image, in that order. A failure stands in
/// for the image.
fn deliver<B: Os>(
    os: &B,
    read: &mut WindowRead,
    window: WindowTarget,
    shot: WindowShot,
) -> Result<WindowImage, Refusal> {
    let encoding = read.encoding;
    let (image, region) = match read.crop {
        Some(crop) => {
            let (pixels, area) = crop.apply(shot.pixels.image, shot.pixels.native)?;
            (pixels, Some(area))
        }
        None => (shot.pixels.image, None),
    };
    let mut cap = read.image_cap(os);
    // A compositor preview is already smaller than its window: the caps apply
    // to its pixels, the scale to the window. The caller's own cap stands.
    if os.capabilities().previews && read.max_image_dimension.is_none() {
        cap = long_edge(image.dimensions()?, cap, MODEL_PIXELS);
    }
    // Output pixels of a scaled window reach its own size in this one resize.
    let (w, h) = shot.pixels.native;
    let native = w.max(h);
    if region.is_none() && image.dimensions()? != (w, h) && (cap == 0 || native < cap) {
        cap = native;
    }
    let (bytes, width, height) = image.encode(cap, encoding)?;
    let size = ImageSize {
        delivered: (width, height),
        original: shot.pixels.native,
    };
    let session = read.call.session();
    let ended = session.is_some_and(crate::session::is_session_ended);
    // The registry holds PNGs that actions may name, so not a JPEG, a preview
    // or the read of a session that is gone.
    let actionable = encoding == ScreenshotEncoding::Png && !read.view.observation_only && !ended;
    let (content, unsaved, png) = match read.screenshot_out_file.take() {
        Some(path) => {
            let png = actionable.then(|| bytes.clone());
            (None, Some((path, bytes)), png)
        }
        None => {
            let content = image_content(&bytes, encoding);
            (Some(content), None, actionable.then_some(bytes))
        }
    };
    // Before any byte reaches the disk: the screen can lock at any moment.
    os.admit_capture()?;
    let (pid, window_id) = (window.pid.0, window.window.0);
    let target = CaptureTarget::Window { pid, window_id };
    let register = |png| {
        register(
            os,
            session,
            target,
            png,
            size.delivered,
            size.original,
            region,
        )
    };
    let capture_id = png.map(register).transpose()?.flatten();
    let file = match unsaved {
        Some((path, bytes)) => match std::fs::write(&path, bytes) {
            Ok(()) => Some(path),
            Err(error) => {
                let detail = format!("the image could not be written to {path}: {error}");
                let refusal = Refusal::new(RefusalCode::CaptureUnavailable, detail);
                return Err(refusal.effect(Effect::Failed));
            }
        },
        None => None,
    };
    Ok(WindowImage {
        region,
        size,
        encoding,
        content,
        file,
        capture_id,
        extent: shot.extent,
        composited: shot.composited,
        overlay: shot.overlay,
    })
}

/// What pixels of this read, or of the last screenshot, are measured against.
/// Where the image was matched to a rectangle of points, it is that one.
fn geometry(
    points: bool,
    image: Option<&WindowImage>,
    facts: Option<&WindowFacts>,
) -> Option<WindowGeometry> {
    let facts = facts?;
    let shown = match image.map(|image| &image.extent) {
        Some(Extent::At(frame)) if points => Some(frame),
        _ => facts.frame.as_ref(),
    };
    let [_, _, w, h] = shown?.sides();
    (w > 0.0 && h > 0.0).then_some(())?;
    Some(WindowGeometry::new((w, h), facts.scale?))
}

/// Record one read and write its response.
/// Data needed to render a read. Native element handles already belong to
/// the session ring and are never transferred to the transport.
pub struct WindowObservation {
    pub window: WindowTarget,
    pub(crate) platform: cua_driver_contract::Platform,
    pub(crate) walked: Option<Walked<()>>,
    pub(crate) image: Option<WindowImage>,
    pub(crate) facts: Option<WindowFacts>,
    pub(crate) background: Option<(BackgroundTargetFacts, BackgroundAction)>,
    pub(crate) timings: Timings,
    pub(crate) attempts: Option<Vec<crate::os::ShotAttempt>>,
    pub(crate) encode: Duration,
    pub(crate) view: WindowView,
    pub(crate) update: SnapshotUpdate,
    pub(crate) failure: Option<Refusal>,
}
fn finish<B: Os>(
    os: &B,
    mut read: WindowRead,
    observed: Observed<B::Snapshot>,
) -> Result<WindowObservation, Refusal> {
    let Observed {
        window,
        mut walked,
        shot,
        facts,
        background,
        timings,
    } = observed;
    let (pid, window_id) = window.key();
    let started = Instant::now();
    let attempts = shot.as_ref().map(|shot| shot.attempts.clone());
    let (image, failure) = match shot.map(|read| read.shot) {
        None => (None, None),
        Some(shot) => match shot.and_then(|shot| deliver(os, &mut read, window, shot)) {
            Ok(image) => (Some(image), None),
            Err(refusal) if read.crop.is_some() => {
                return Err(refusal.target(window.pid.0, window.window.0))
            }
            Err(refusal) => (None, Some(refusal.target(window.pid.0, window.window.0))),
        },
    };
    let encode = started.elapsed();
    let WindowRead { call, view, .. } = read;

    let update = if view.observation_only {
        SnapshotUpdate::default()
    } else {
        let taken = image.as_ref().map(|image| {
            let ImageSize {
                delivered,
                original,
            } = image.size;
            let scale = crate::element_frame::capture_scale(delivered, original);
            (scale, original)
        });
        let frame = FrameUpdate::of_read(
            taken,
            failure.as_ref().map(wire::shot_code),
            geometry(os.capabilities().points, image.as_ref(), facts.as_ref()),
        );
        let rows = match &mut walked {
            None => Rows::Keep,
            Some(walked) => walked
                .tree
                .snapshot
                .take()
                .map_or(Rows::Retire, Rows::Replace),
        };
        os.snapshots()
            .record_read(pid, window_id, call.session(), rows, frame)
    };
    let silent = walked.as_ref().and_then(|walked| {
        let timeout_ms = walked.tree.walk.timeout_ms;
        walked.unanswered.map(|waited| (timeout_ms, waited))
    });
    if let Some((timeout_ms, waited)) =
        silent.filter(|_| image.is_none() && os.capabilities().silent_walk_fails)
    {
        let detail = format!(
            "the walk did not return within {} s, past its {timeout_ms} ms timeout_ms",
            waited.as_secs()
        );
        let refusal = Refusal::new(RefusalCode::AppUnresponsive, detail);
        return Err(refusal.target(window.pid.0, window.window.0));
    }
    let failure = match failure {
        // Neither half of the read is there.
        Some(refusal) if walked.is_none() => return Err(refusal),
        failure => failure,
    };
    let walked = walked.map(|w| {
        let RawTree {
            nodes,
            text,
            walk,
            complete,
            page_pending,
            source,
            ..
        } = w.tree;
        Walked {
            tree: RawTree {
                nodes,
                text,
                walk,
                complete,
                page_pending,
                source,
                snapshot: None,
            },
            bound: w.bound,
            shortfall: w.shortfall,
            unanswered: w.unanswered,
        }
    });
    Ok(WindowObservation {
        platform: B::PLATFORM,
        window,
        walked,
        image,
        facts,
        background,
        timings,
        attempts,
        encode,
        view,
        update,
        failure,
    })
}

#[cfg(test)]
pub(crate) mod tests;
