// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What one runtime remembers of the windows it read.
//!
//! [`Observations`] is the one store behind every `get_window_state` read. It
//! keeps three things:
//!
//! * the reads, by snapshot id. The rows (and any native handles they hold) of
//!   a session's latest read of a window resolve its element tokens. The text
//!   the read printed outlives them, as the baseline of a `since` diff. The bare
//!   id outlives both, so a refusal can still name the process it came from.
//! * per session and window: the read that is current, how many reads printed
//!   rows, and the screenshot its pixels refer to. Another session's read
//!   changes none of it.
//! * per window: the `ui_tree_revision` every session shares.

mod refusal;
#[cfg(test)]
mod tests;

use crate::element_token::{
    format_snapshot_id, mint_snapshot_id, parse_snapshot_handle, parse_token, CurrentSnapshot,
    ResolvedElement, TokenOwner, LRU_CAP_PER_PID,
};
use crate::protocol::ToolResult;
use crate::walk_budget::cold_start::ColdStartTracker;
use crate::window_state_view::ViewKey;
pub use refusal::ObservationRefusal;
use refusal::{Current, MissingFrame, RowMiss};
use serde_json::Value;
use std::any::Any;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::hash::{BuildHasher, BuildHasherDefault, DefaultHasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, RwLock, Weak};
use std::time::{Duration, Instant};

/// How many retired reads a runtime remembers.
const RETIRED_READS: usize = 256;
/// Printed texts remembered per window, across windows, and for how long.
const TEXTS_PER_WINDOW: usize = 8;
const TEXTS: usize = 32;
const TEXT_TTL: Duration = Duration::from_secs(15 * 60);
/// Windows whose revision is remembered; the least recently read is dropped.
const WINDOWS: usize = 64;
/// Views compared per window for its revision; the oldest is dropped.
const VIEWS_PER_WINDOW: usize = 4;
/// Longest owner chain followed when deciding whether a window is owned by a
/// snapshot's window (dialog over dialog over main window).
const MAX_OWNER_DEPTH: usize = 8;

/// Identity of a retained row. Dispatch and recording resolve the same address.
#[derive(Clone, Copy, Debug)]
pub struct ElementAddress<'a> {
    pub pid: i32,
    pub token: &'a str,
    pub window_id: Option<u64>,
    pub session: Option<&'a str>,
}

pub trait SnapshotPayload: Send + Sync + 'static {
    type Element;
    fn len(&self) -> usize;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    fn retain(&self, index: usize) -> Option<Self::Element>;
}

/// The rows of a registry whose platform publishes none.
impl SnapshotPayload for () {
    type Element = ();
    fn len(&self) -> usize {
        0
    }
    fn retain(&self, _index: usize) -> Option<()> {
        None
    }
}

/// Changes made by one window observation, including any token invalidations.
#[derive(Default)]
pub struct SnapshotUpdate {
    pub id: Option<u32>,
    pub refreshed: bool,
    /// True when the read was stored (false when skipped for an
    /// observation-only read or a session that has already ended).
    pub recorded: bool,
    /// True when this recorded read stored a newly captured screenshot frame.
    pub frame_captured: bool,
    pub invalidated: Vec<u32>,
}

/// What a screenshot's pixels are measured against: the window's size and the
/// scale of the display it is on. An image taken at one geometry maps to the
/// wrong place at another.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WindowGeometry {
    pub width: f64,
    pub height: f64,
    pub display_scale: f64,
}

impl WindowGeometry {
    pub fn new((width, height): (f64, f64), display_scale: f64) -> Self {
        Self {
            width,
            height,
            display_scale,
        }
    }

    fn matches(self, other: Self) -> bool {
        (self.width - other.width).abs() < 0.5
            && (self.height - other.height).abs() < 0.5
            && (self.display_scale - other.display_scale).abs() < 1e-3
    }
}

/// What one window read learned about the window's screenshot frame.
#[derive(Clone, Debug, PartialEq)]
pub enum FrameUpdate {
    /// A verified screenshot was delivered at `scale` (native / delivered
    /// image width).
    Captured {
        scale: f64,
        /// Its size before it was scaled down, if that was measured.
        native: Option<(u32, u32)>,
        geometry: Option<WindowGeometry>,
    },
    /// No screenshot was requested (for example `include_screenshot: false`).
    /// The caller's last image still describes the window while its geometry
    /// is known and unchanged.
    Omitted { geometry: Option<WindowGeometry> },
    /// A requested screenshot failed or could not be validated. Never inherits
    /// a prior frame.
    Failed { code: String, timed_out: bool },
}

impl FrameUpdate {
    /// The frame of a read that delivered an image at a scale, from one of a
    /// native size, failed to with an error code and whether it timed out, or
    /// asked for none.
    pub fn of_read(
        image: Option<(f64, (u32, u32))>,
        failed: Option<(&str, bool)>,
        geometry: Option<WindowGeometry>,
    ) -> Self {
        match (image, failed) {
            (Some((scale, native)), _) => Self::Captured {
                scale,
                native: Some(native),
                geometry,
            },
            (None, Some((code, timed_out))) => Self::Failed {
                code: code.to_owned(),
                timed_out,
            },
            (None, None) => Self::Omitted { geometry },
        }
    }
}

/// What one window read did to the rows element tokens name.
pub enum Rows<S> {
    /// The read walked no tree, so the current rows stand.
    Keep,
    Replace(S),
    /// The walk could not be tied to this window, so its rows are stale.
    Retire,
}

impl<S> From<Option<S>> for Rows<S> {
    fn from(walked: Option<S>) -> Self {
        walked.map_or(Self::Keep, Self::Replace)
    }
}

#[derive(Clone, Copy, Debug)]
struct CoordinateFrame {
    context: ScreenshotContext,
    native: Option<(u32, u32)>,
    geometry: Option<WindowGeometry>,
}

impl FrameUpdate {
    fn apply(self, previous: Option<Frame>) -> Frame {
        match self {
            Self::Captured {
                scale,
                native,
                geometry,
            } => {
                static NEXT_FRAME_ID: AtomicU64 = AtomicU64::new(1);
                Ok(CoordinateFrame {
                    context: ScreenshotContext {
                        frame_id: NEXT_FRAME_ID.fetch_add(1, Ordering::Relaxed),
                        scale,
                    },
                    native,
                    geometry,
                })
            }
            Self::Failed { code, timed_out } => {
                Err(MissingFrame::CaptureFailed { code, timed_out })
            }
            Self::Omitted { geometry } => {
                let previous = previous
                    .and_then(Result::ok)
                    .ok_or(MissingFrame::NoScreenshot)?;
                match previous.geometry.zip(geometry) {
                    Some((then, now)) if then.matches(now) => Ok(previous),
                    Some(_) => Err(MissingFrame::WindowResized),
                    None => Err(MissingFrame::NoScreenshot),
                }
            }
        }
    }
}

/// The screenshot a session's pixel coordinates refer to.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScreenshotContext {
    /// Minted for every new image, so a refresh at an unchanged scale still
    /// retires contexts taken against the image it replaced.
    pub frame_id: u64,
    pub scale: f64,
}

/// The window, and the session that looked at it.
type Place = (i32, u64, Option<String>);

/// One read of a window that printed rows.
struct Read<S> {
    pid: i32,
    window_id: u64,
    session: Option<String>,
    /// Present while the read is its session's current one of the window, so
    /// another session's read never retires its tokens.
    rows: Option<S>,
    names: RowNames,
    text: Option<ReadText>,
}

/// What a read printed.
#[derive(Clone)]
pub(crate) struct ReadText {
    pub pid: i32,
    pub window_id: u64,
    pub view: ViewKey,
    pub markdown: Arc<str>,
    at: Instant,
}

impl ReadText {
    fn fresh(&self) -> bool {
        self.at.elapsed() <= TEXT_TTL
    }
}

type Frame = Result<CoordinateFrame, MissingFrame>;

/// What one session knows of one window.
#[derive(Default)]
struct Seen {
    /// The latest read that printed rows; the current one while it has them.
    latest: Option<u32>,
    /// How many reads printed rows. A bare row number names a read only while
    /// its caller has read the window exactly once, because a second read can
    /// put a different element at the same row. The count outlives eviction
    /// and the session, so the *second* read is what stops a row from the
    /// first being re-pointed.
    reads: u32,
    /// The image the session's window pixels refer to, or why there is none,
    /// and when it was learned. It outlives the rows of the read that
    /// delivered it: a later tree read checks it and does not replace it.
    frame: Option<(u64, Frame)>,
}

/// What every session shares about one window.
#[derive(Default)]
struct WindowTree {
    revision: Option<u64>,
    /// Row hash of the last read of each view, most recent last.
    views: VecDeque<(ViewKey, u64)>,
    /// The latest read whose rows belong to the window, whoever made it.
    newest: Option<u32>,
    touched: u64,
}

/// Roles and labels by row number, as the caller saw them.
pub(crate) type RowNames = HashMap<usize, crate::HostElement>;

struct State<S> {
    reads: BTreeMap<u32, Read<S>>,
    /// The reads without rows, in the order they lost them.
    retired: VecDeque<u32>,
    seen: BTreeMap<Place, Seen>,
    windows: HashMap<(i32, u64), WindowTree>,

    clock: u64,
}

impl<S> Default for State<S> {
    fn default() -> Self {
        Self {
            reads: BTreeMap::new(),
            retired: VecDeque::new(),
            seen: BTreeMap::new(),
            windows: HashMap::new(),

            clock: 0,
        }
    }
}

impl<S> State<S> {
    fn tick(&mut self) -> u64 {
        self.clock += 1;
        self.clock
    }

    /// The reads of `pid` whose rows are current, oldest first.
    fn current(&self, pid: i32) -> impl Iterator<Item = (Current, &Read<S>)> {
        self.reads
            .iter()
            .filter(move |(_, read)| read.pid == pid && read.rows.is_some())
            .map(|(&id, read)| {
                let window_id = read.window_id;
                (Current { id, window_id }, read)
            })
    }

    fn current_of(&self, pid: i32, session: Option<&str>) -> Vec<Current> {
        self.current(pid)
            .filter(|(_, read)| read.session.as_deref() == session)
            .map(|(current, _)| current)
            .collect()
    }

    // Suggest the caller's own snapshots first, falling back to any live read.
    fn suggested(&self, pid: i32, session: Option<&str>) -> Vec<Current> {
        match self.current_of(pid, session) {
            own if own.is_empty() => self.current(pid).map(|(read, _)| read).collect(),
            own => own,
        }
    }

    /// The snapshots `session` holds for `pid`, in the shape every stale
    /// refusal reports. Another session's snapshots are left out: their tokens
    /// are not the caller's to switch to.
    fn named_current(&self, pid: i32, session: Option<&str>) -> Vec<CurrentSnapshot> {
        self.current_of(pid, session)
            .into_iter()
            .map(|read| CurrentSnapshot {
                snapshot_id: format_snapshot_id(read.id),
                window_id: read.window_id,
            })
            .collect()
    }

    /// The read `id` names, while its rows are current.
    fn live(&self, id: u32) -> Option<(&Read<S>, &S)> {
        let read = self.reads.get(&id)?;
        Some((read, read.rows.as_ref()?))
    }

    fn seen_by(&self, pid: i32, window_id: u64, session: Option<&str>) -> Option<&Seen> {
        self.seen.get(&(pid, window_id, session.map(str::to_owned)))
    }

    /// The windows of `pid` some session has a frame verdict for.
    fn frames(&self, pid: i32) -> impl Iterator<Item = (&Place, u64, &Frame)> {
        self.seen
            .range((pid, 0, None)..)
            .take_while(move |((of, ..), _)| *of == pid)
            .filter_map(|(place, seen)| {
                let (at, frame) = seen.frame.as_ref()?;
                Some((place, *at, frame))
            })
    }

    fn update_frame(&mut self, place: &Place, update: FrameUpdate) {
        let now = self.tick();
        let previous = self
            .seen
            .get_mut(place)
            .and_then(|seen| seen.frame.take())
            .map(|(_, frame)| frame);
        let held = || self.frames(place.0).filter(|(of, ..)| of.2 == place.2);
        if held().count() == LRU_CAP_PER_PID {
            let oldest = held().min_by_key(|(_, at, _)| *at);
            if let Some(oldest) = oldest.map(|(of, ..)| of.clone()) {
                self.seen.entry(oldest).or_default().frame = None;
            }
        }
        self.seen.entry(place.clone()).or_default().frame = Some((now, update.apply(previous)));
    }

    /// Publish the rows of one read. The rows it replaces are returned so
    /// their native handles are released outside the lock.
    fn publish(&mut self, id: u32, place: &Place, rows: S) -> Vec<(u32, S)> {
        let (pid, window_id, session) = place;
        let held = self.current_of(*pid, session.as_deref());
        let replaced = held
            .iter()
            .find(|read| read.window_id == *window_id)
            .or_else(|| held.first().filter(|_| held.len() == LRU_CAP_PER_PID))
            .map(|read| read.id);
        let retired = self.retire(replaced);
        self.reads.insert(
            id,
            Read {
                pid: *pid,
                window_id: *window_id,
                session: session.clone(),
                rows: Some(rows),
                names: RowNames::new(),
                text: None,
            },
        );
        let seen = self.seen.entry(place.clone()).or_default();
        seen.latest = Some(id);
        seen.reads = seen.reads.saturating_add(1);
        self.window((*pid, *window_id)).newest = Some(id);
        retired
    }

    /// Take the rows of these reads.
    fn retire(&mut self, ids: impl IntoIterator<Item = u32>) -> Vec<(u32, S)> {
        let mut gone = Vec::new();
        for id in ids {
            if let Some(rows) = self.reads.get_mut(&id).and_then(|read| read.rows.take()) {
                gone.push((id, rows));
                self.remember_retired(id);
            }
        }
        gone
    }

    fn remember_retired(&mut self, id: u32) {
        self.retired.push_back(id);
        if self.retired.len() > RETIRED_READS {
            if let Some(oldest) = self.retired.pop_front() {
                self.reads.remove(&oldest);
            }
        }
    }

    /// The window's shared state, dropping the least recently read window when
    /// this one is new and there is no room.
    fn window(&mut self, window: (i32, u64)) -> &mut WindowTree {
        let now = self.tick();
        if self.windows.len() == WINDOWS && !self.windows.contains_key(&window) {
            let oldest = self.windows.iter().min_by_key(|(_, tree)| tree.touched);
            if let Some(oldest) = oldest.map(|(key, _)| *key) {
                self.windows.remove(&oldest);
            }
        }
        let tree = self.windows.entry(window).or_default();
        tree.touched = now;
        tree
    }

    /// Forget texts past their age, then the oldest past their number.
    fn trim_texts(&mut self) {
        let mut in_window: HashMap<(i32, u64), usize> = HashMap::new();
        let mut total = 0;
        for read in self.reads.values_mut().rev() {
            if read.text.is_none() {
                continue;
            }
            let count = in_window.entry((read.pid, read.window_id)).or_default();
            let keep = *count < TEXTS_PER_WINDOW
                && total < TEXTS
                && read.text.as_ref().is_some_and(ReadText::fresh);
            if keep {
                *count += 1;
                total += 1;
            } else {
                read.text = None;
            }
        }
    }
}

/// The snapshot a bare row number refers to: the one this caller's single read
/// of the window printed, which is then still the window's current one.
///
/// A bare row number carries no snapshot id, so the only read it can honestly
/// name is one the caller made and that nothing has since replaced. Every other
/// case is refused, because the alternative is acting on whatever element now
/// occupies that row — a different element, reported as a success. The caller
/// recovers by passing the full `s<id>:<row>` token it needs to be exact.
fn row_snapshot<S>(
    state: &State<S>,
    pid: i32,
    session: Option<&str>,
    window_id: Option<u64>,
) -> Result<u32, RowMiss> {
    let own = state.current_of(pid, session);
    let any: Vec<Current> = state.current(pid).map(|(current, _)| current).collect();
    let attributed = |read: Current| match state.seen_by(pid, read.window_id, session) {
        Some(seen) if seen.reads == 1 => Ok(read.id),
        _ => Err(RowMiss::Reread(read)),
    };
    // Only another session read the window: no read of this caller's is
    // behind the row, and the refusal names that session's full token.
    match window_id {
        Some(window_id) => {
            let of_window = |reads: &[Current]| {
                let mut reads = reads.iter();
                reads.find(|read| read.window_id == window_id).copied()
            };
            match of_window(&own) {
                Some(read) => attributed(read),
                None => Err(of_window(&any).map_or(RowMiss::NoSnapshot, RowMiss::NotRead)),
            }
        }
        None => match (own.as_slice(), any.as_slice()) {
            ([only], _) => attributed(*only),
            ([], [only]) => Err(RowMiss::NotRead(*only)),
            ([], []) => Err(RowMiss::NoSnapshot),
            _ => Err(RowMiss::Ambiguous),
        },
    }
}

/// Maps a window id to the window that owns it (a dialog's owner, a sheet's
/// parent), or `None` for a window nothing owns. The platform adapter
/// supplies it; the core only walks the chain.
pub type WindowOwnerResolver = Arc<dyn Fn(u64) -> Option<u64> + Send + Sync>;

pub struct Observations<S: SnapshotPayload> {
    runtime_scope: String,
    revision: Arc<std::sync::atomic::AtomicU64>,
    inner: Mutex<State<S>>,
    window_owner: RwLock<Option<WindowOwnerResolver>>,
    first_reads: Mutex<ColdStartTracker>,
}

impl<S: SnapshotPayload> Default for Observations<S> {
    fn default() -> Self {
        Self::new()
    }
}

impl<S: SnapshotPayload> Observations<S> {
    pub fn new() -> Self {
        Self {
            runtime_scope: current_runtime_scope(),
            revision: Default::default(),
            inner: Mutex::default(),
            window_owner: RwLock::new(None),
            first_reads: Mutex::default(),
        }
    }

    pub(crate) fn scoped(id: &str, revision: Arc<std::sync::atomic::AtomicU64>) -> Arc<Self> {
        let mut store = Self::new();
        store.revision = revision;
        store.runtime_scope = id.to_owned();
        let store = Arc::new(store);
        register_runtime_store(&store);
        store
    }
    /// Which windows had the longer budget of a first walk.
    pub(crate) fn first_reads(&self) -> MutexGuard<'_, ColdStartTracker> {
        self.first_reads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn state(&self) -> MutexGuard<'_, State<S>> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Teach the store which windows are owned by which, so an element token
    /// read from an owner window's snapshot also addresses the owner's dialogs
    /// by their own `window_id`. Platforms whose dialogs are separate windows
    /// but whose accessibility tree nests them under the owner (Windows UIA)
    /// install this; without it every window_id mismatch is refused.
    pub fn set_window_owner_resolver(&self, resolver: WindowOwnerResolver) {
        *self.window_owner.write().unwrap() = Some(resolver);
    }

    /// Whether `window_id` is `owner` itself or a window `owner` (transitively) owns.
    fn window_is_or_owned_by(&self, window_id: u64, owner: u64) -> bool {
        if window_id == owner {
            return true;
        }
        let guard = self.window_owner.read().unwrap();
        let Some(resolve) = guard.as_ref() else {
            return false;
        };
        let mut current = window_id;
        for _ in 0..MAX_OWNER_DEPTH {
            match resolve(current) {
                Some(next) if next == owner => return true,
                Some(next) if next != current => current = next,
                _ => return false,
            }
        }
        false
    }

    pub fn publish(&self, pid: i32, window_id: u64, payload: S) -> u32 {
        self.publish_for_session(pid, window_id, payload, None, None)
            .expect("anonymous snapshot publication cannot be retired")
            .0
    }

    /// Publish rows under a snapshot id the test chose.
    #[cfg(test)]
    pub(crate) fn publish_as(&self, id: u32, pid: i32, window_id: u64, rows: S) {
        self.state().publish(id, &(pid, window_id, None), rows);
    }

    /// Publish rows and an optional screenshot `scale` (native / delivered
    /// image width) of unknown geometry, returning the snapshot id and the ids
    /// it retired. `None` when the session already ended.
    pub fn publish_for_session(
        &self,
        pid: i32,
        window_id: u64,
        payload: S,
        session: Option<&str>,
        scale: Option<f64>,
    ) -> Option<(u32, Vec<u32>)> {
        let geometry = None;
        let frame = scale.map_or(FrameUpdate::Omitted { geometry }, |scale| {
            FrameUpdate::Captured {
                scale,
                native: None,
                geometry,
            }
        });
        let update = self.record_read(pid, window_id, session, Rows::Replace(payload), frame);
        Some((update.id?, update.invalidated))
    }

    /// Record what one window read learned about the window's rows and its
    /// screenshot frame. Both change under one lock, but neither replaces the
    /// other: a screenshot-only read keeps the rows, and a tree-only read
    /// keeps the frame while the window's geometry holds. A read completing
    /// after its session ended is discarded instead of resurrecting it.
    pub fn record_read(
        &self,
        pid: i32,
        window_id: u64,
        session: Option<&str>,
        rows: Rows<S>,
        frame: FrameUpdate,
    ) -> SnapshotUpdate {
        let place = (pid, window_id, session.map(str::to_owned));
        let mut state = self.state();
        if session.is_some_and(crate::session::is_session_ended) {
            return SnapshotUpdate::default();
        }
        let captured = matches!(frame, FrameUpdate::Captured { .. });
        state.update_frame(&place, frame);
        let latest = state.seen.get(&place).and_then(|seen| seen.latest);
        let (id, retired) = match rows {
            Rows::Keep => {
                let id = latest.filter(|id| {
                    captured && state.live(*id).is_some_and(|(_, rows)| !rows.is_empty())
                });
                return SnapshotUpdate {
                    id,
                    refreshed: id.is_some(),
                    recorded: true,
                    frame_captured: captured,
                    invalidated: Vec::new(),
                };
            }
            Rows::Replace(rows) => {
                let id = mint_snapshot_id();
                (Some(id), state.publish(id, &place, rows))
            }
            Rows::Retire => {
                state.window((pid, window_id)).newest = None;
                (None, state.retire(latest))
            }
        };
        drop(state);
        SnapshotUpdate {
            id,
            refreshed: false,
            recorded: true,
            frame_captured: captured,
            invalidated: retired.iter().map(|(id, _)| *id).collect(),
        }
    }

    /// The image `session`'s window pixels refer to. Without a window, every
    /// window the session read in the process must agree on one transform.
    pub fn screenshot_context(
        &self,
        pid: i32,
        window_id: Option<u64>,
        session: Option<&str>,
    ) -> Result<ScreenshotContext, ObservationRefusal> {
        let state = self.state();
        let frame = match window_id {
            Some(window_id) => state
                .seen_by(pid, window_id, session)
                .and_then(|seen| seen.frame.as_ref())
                .map(|(_, frame)| frame.clone())
                .unwrap_or_else(|| {
                    let elsewhere = state
                        .frames(pid)
                        .any(|(of, _, frame)| of.1 == window_id && frame.is_ok());
                    Err(if elsewhere {
                        MissingFrame::OtherSession
                    } else {
                        MissingFrame::WindowNeverRead
                    })
                }),
            None => {
                let mut own: Vec<_> = state
                    .frames(pid)
                    .filter(|(of, ..)| of.2.as_deref() == session)
                    .map(|(_, at, frame)| (at, frame))
                    .collect();
                own.sort_unstable_by_key(|(at, _)| *at);
                match own.as_slice() {
                    [] => Err(MissingFrame::WindowNeverRead),
                    [(_, only)] => (*only).clone(),
                    [(_, Ok(first)), rest @ ..]
                        if rest.iter().all(|(_, other)| {
                            other.as_ref().is_ok_and(|other| {
                                (other.context.scale - first.context.scale).abs() < 1e-9
                            })
                        }) =>
                    {
                        Ok(*first)
                    }
                    _ => Err(MissingFrame::Ambiguous),
                }
            }
        };
        frame
            .map(|frame| frame.context)
            .map_err(|why| refusal::screenshot_context(pid, window_id, &why))
    }

    /// The native-image / delivered-image scale for a window-relative pixel
    /// action: 1.0 for a trusted in-process call whose pixels are already
    /// native ([`crate::command::Pixels::Native`]), otherwise the scale of the
    /// session's current screenshot of the window (refused without one).
    pub fn screenshot_scale(
        &self,
        pid: i32,
        window_id: Option<u64>,
        call: &crate::command::Call,
    ) -> Result<f64, ObservationRefusal> {
        if call.pixels == crate::command::Pixels::Native {
            return Ok(1.0);
        }
        self.screenshot_context(pid, window_id, call.session())
            .map(|context| context.scale)
    }

    /// Drop everything an ended session read, returning how many snapshots
    /// that retired.
    pub fn retire_session_screenshots(&self, session: &str) -> usize {
        let retired = {
            let mut state = self.state();
            for ((.., owner), seen) in &mut state.seen {
                if owner.as_deref() == Some(session) {
                    seen.frame = None;
                }
            }
            let own: Vec<u32> = state
                .reads
                .iter()
                .filter(|(_, read)| read.session.as_deref() == Some(session))
                .map(|(id, _)| *id)
                .collect();
            state.retire(own)
        };
        retired.len()
    }

    /// Forget everything, returning how many processes had a current snapshot.
    pub fn clear(&self) -> usize {
        let gone = std::mem::take(&mut *self.state());
        let live = gone.reads.values().filter(|read| read.rows.is_some());
        live.map(|read| read.pid).collect::<BTreeSet<_>>().len()
    }

    pub fn window_for_snapshot(&self, pid: i32, snapshot_id: u32) -> Option<u64> {
        let state = self.state();
        let (read, _) = state.live(snapshot_id)?;
        (read.pid == pid).then_some(read.window_id)
    }

    /// The pid an `element_token` was minted for, found without the caller
    /// naming it. Snapshot ids are unique per runtime, so a token alone names
    /// its snapshot, window and process. `None` when the token is absent,
    /// malformed, or no longer current; callers then fall back to the
    /// ordinary missing-`pid` error.
    pub fn pid_for_token(&self, args: &Value) -> Option<i32> {
        self.window_for_token(args).map(|(pid, _)| pid)
    }

    /// Who a call's `element_token` belonged to, and that process's current
    /// snapshots, for the refusal [`crate::element_token::fill_pid_from_token`]
    /// reports when the token is gone.
    ///
    /// The pid is looked up for retired snapshots too, so a token one read
    /// behind still names the process and the refusal can say what replaced it.
    /// A token this runtime never minted — or one whose retirement has aged out
    /// of [`RETIRED_READS`] — is reported as unattributed rather than guessed.
    pub fn token_owner(&self, args: &Value) -> TokenOwner {
        let state = self.state();
        let Some((id, read)) =
            token_snapshot(args).and_then(|id| Some((id, state.reads.get(&id)?)))
        else {
            return TokenOwner::default();
        };
        let session = self.session_for(args.get("session").and_then(Value::as_str));
        TokenOwner {
            pid: Some(read.pid),
            current: state.named_current(read.pid, session),
            live: state.live(id).is_some(),
        }
    }

    /// An explicit PID wins. Otherwise validate the token in the same
    /// runtime and return the same stale-snapshot evidence as the tool guard.
    pub fn target_pid(&self, args: &Value) -> Result<i32, ToolResult> {
        use crate::tool_args::ArgsExt;
        if !args["pid"].is_null() {
            return args.require_i32("pid");
        }
        crate::element_token::token_target_pid(args, |args| self.token_owner(args))?
            .ok_or_else(|| ToolResult::error("Missing required integer field: pid. Pass pid, or pass an element_token from the current get_window_state (a token names its own pid)."))
    }

    pub(crate) fn snapshot_window(&self, pid: i64, handle: &str) -> Option<u64> {
        self.window_for_snapshot(i32::try_from(pid).ok()?, parse_snapshot_handle(handle)?)
    }

    fn session_for<'a>(&'a self, requested: Option<&'a str>) -> Option<&'a str> {
        if self.runtime_scope == "legacy" {
            requested
        } else {
            Some(&self.runtime_scope)
        }
    }

    pub(crate) fn invalid_token(
        &self,
        pid: i32,
        session: Option<&str>,
        value: &Value,
    ) -> ObservationRefusal {
        refusal::malformed_token(
            value,
            &self.state().suggested(pid, self.session_for(session)),
        )
    }

    /// Keep the role and label of each row of a snapshot, for a host's policy.
    pub(crate) fn name_rows(&self, id: u32, names: RowNames) {
        if let Some(read) = self.state().reads.get_mut(&id) {
            read.names = names;
        }
    }

    /// The role and label of one row of a snapshot that is still held.
    pub(crate) fn describe(&self, id: u32, row: usize) -> Option<crate::HostElement> {
        let state = self.state();
        state.live(id)?;
        state.reads.get(&id)?.names.get(&row).cloned()
    }

    pub(crate) fn locate_token(
        &self,
        address: ElementAddress<'_>,
    ) -> Result<ResolvedElement<S::Element>, ObservationRefusal> {
        let ElementAddress {
            pid,
            token,
            window_id: window_arg,
            session,
        } = address;
        let session = self.session_for(session);
        let state = self.state();
        let (id, row) = match parse_token(token) {
            // A full token names its snapshot by id, whichever session read it.
            Some(named) => named,
            // A bare row number ("11") is the `[11]` of a markdown read. It
            // carries no snapshot id, so it names a read only while that read
            // is still the window's only one; a re-read retires the tree the
            // number came from and the number is refused rather than re-pointed
            // at whatever row [11] now holds.
            None => match token.trim().parse::<usize>() {
                Ok(row) => match row_snapshot(&state, pid, session, window_arg) {
                    Ok(id) => (id, row),
                    Err(miss) => {
                        return Err(refusal::bare_row(
                            pid,
                            row,
                            &state.suggested(pid, session),
                            miss,
                        ))
                    }
                },
                Err(_) => {
                    return Err(refusal::malformed_token(
                        &Value::from(token),
                        &state.suggested(pid, session),
                    ))
                }
            },
        };
        let Some((read, rows)) = state.live(id).filter(|(read, _)| read.pid == pid) else {
            return Err(refusal::stale_token(
                pid,
                &state.named_current(pid, session),
            ));
        };
        // A token from a window's snapshot also names that window's own
        // dialogs: the dialog's elements live in the owner's tree, so the
        // owner stays the delivery window and the dialog's window_id is accepted.
        let owner = read.window_id;
        if let Some(window_id) = window_arg.filter(|id| !self.window_is_or_owned_by(*id, owner)) {
            return Err(refusal::other_window(token, owner, window_id));
        }
        let element = rows
            .retain(row)
            .ok_or_else(|| refusal::row_out_of_range(id, row, rows.len()))?;
        Ok(ResolvedElement::Element {
            snapshot_id: id,
            window_id: owner,
            element_index: row,
            element,
        })
    }
}

/// The snapshot id in a call's `element_token`.
fn token_snapshot(args: &Value) -> Option<u32> {
    let (id, _) = parse_token(args.get("element_token")?.as_str()?)?;
    Some(id)
}

/// The store as code without the platform's element type uses it.
pub(crate) trait ReadLog: Any + Send + Sync {
    /// The `(pid, window_id)` a live `element_token` was minted for. `None`
    /// when the token is absent, malformed, or no longer current.
    fn window_for_token(&self, args: &Value) -> Option<(i32, u64)>;

    /// The window a snapshot was read from, for as long as it is remembered.
    fn window_of(&self, snapshot: u32) -> Option<(i32, u64)>;

    /// The size in pixels of the last verified screenshot of the window at
    /// this geometry, whichever session took it.
    fn native_size(&self, window: (i32, u64), geometry: WindowGeometry) -> Option<(u32, u32)>;

    /// The window's `ui_tree_revision`, when this runtime has read its tree.
    fn revision(&self, window: (i32, u64)) -> Option<u64>;

    /// Record the rows a tree read printed and return the window's revision.
    ///
    /// The first read of a window, and a read whose rows differ from the last
    /// read of the same view, take a new revision. A view read for the first
    /// time keeps the window's revision: there is no earlier read of it to
    /// compare with.
    fn revise(&self, window: (i32, u64), view: &ViewKey, markdown: &str) -> u64;

    /// Remember what a read printed. A screenshot-only read keeps its snapshot
    /// id and prints no tree; it does not erase the rows that snapshot's
    /// tokens were read from.
    fn remember_text(&self, snapshot: u32, window: (i32, u64), view: &ViewKey, markdown: &str);

    fn text(&self, snapshot: u32) -> Option<ReadText>;

    /// The latest remembered read of the window in this view, other than
    /// `except`.
    fn latest_text(&self, window: (i32, u64), view: &ViewKey, except: Option<u32>) -> Option<u32>;

    fn clear(&self) -> usize;
}

impl<S: SnapshotPayload> ReadLog for Observations<S> {
    fn window_for_token(&self, args: &Value) -> Option<(i32, u64)> {
        let state = self.state();
        let (read, _) = state.live(token_snapshot(args)?)?;
        Some((read.pid, read.window_id))
    }

    fn window_of(&self, snapshot: u32) -> Option<(i32, u64)> {
        let state = self.state();
        let read = state.reads.get(&snapshot)?;
        Some((read.pid, read.window_id))
    }

    fn native_size(&self, (pid, window): (i32, u64), now: WindowGeometry) -> Option<(u32, u32)> {
        let state = self.state();
        let of_window = state.frames(pid).filter(|(of, ..)| of.1 == window);
        let sized = of_window.filter_map(|(_, at, frame)| {
            let frame = frame.as_ref().ok()?;
            let same = frame.geometry.is_some_and(|then| then.matches(now));
            Some((at, frame.native.filter(|_| same)?))
        });
        sized.max_by_key(|(at, _)| *at).map(|(_, size)| size)
    }

    fn revision(&self, window: (i32, u64)) -> Option<u64> {
        self.state().windows.get(&window)?.revision
    }

    fn revise(&self, window: (i32, u64), view: &ViewKey, markdown: &str) -> u64 {
        let hash = BuildHasherDefault::<DefaultHasher>::default().hash_one(markdown);
        let mut state = self.state();

        let tree = state.window(window);
        let at = tree.views.iter().position(|(key, _)| key == view);
        let previous = at.and_then(|at| tree.views.remove(at));
        if tree.views.len() == VIEWS_PER_WINDOW {
            tree.views.pop_front();
        }
        tree.views.push_back((view.clone(), hash));
        match tree.revision {
            Some(revision) if previous.is_none_or(|(_, before)| before == hash) => revision,
            _ => {
                let mut next = 0;
                self.revision
                    .fetch_update(
                        std::sync::atomic::Ordering::Relaxed,
                        std::sync::atomic::Ordering::Relaxed,
                        |last| {
                            next = next_revision(last);
                            Some(next)
                        },
                    )
                    .unwrap();
                tree.revision = Some(next);

                next
            }
        }
    }

    fn remember_text(
        &self,
        snapshot: u32,
        (pid, window_id): (i32, u64),
        view: &ViewKey,
        markdown: &str,
    ) {
        let text = Some(ReadText {
            pid,
            window_id,
            view: view.clone(),
            markdown: markdown.into(),
            at: Instant::now(),
        });
        let mut state = self.state();
        if let Some(read) = state.reads.get_mut(&snapshot) {
            if markdown.trim().is_empty() && read.text.is_some() {
                return;
            }
            read.text = text;
        } else {
            // Its rows are already gone.
            let read = Read {
                pid,
                window_id,
                session: None,
                rows: None,
                names: RowNames::new(),
                text,
            };
            state.reads.insert(snapshot, read);
            state.remember_retired(snapshot);
        }
        state.trim_texts();
    }

    fn text(&self, snapshot: u32) -> Option<ReadText> {
        let state = self.state();
        let text = state.reads.get(&snapshot)?.text.as_ref()?;
        text.fresh().then(|| text.clone())
    }

    fn latest_text(&self, window: (i32, u64), view: &ViewKey, except: Option<u32>) -> Option<u32> {
        let state = self.state();
        let mut reads = state.reads.iter().rev();
        reads
            .find(|(id, read)| {
                Some(**id) != except
                    && (read.pid, read.window_id) == window
                    && read
                        .text
                        .as_ref()
                        .is_some_and(|text| text.view == *view && text.fresh())
            })
            .map(|(id, _)| *id)
    }

    fn clear(&self) -> usize {
        Observations::clear(self)
    }
}

/// The larger of the previous revision plus one and the wall clock in
/// microseconds. Revisions only grow, and one handed out by an earlier driver
/// process stays below those of a later process unless the system clock was
/// set back between them.
fn next_revision(last: u64) -> u64 {
    let now_us = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_micros() as u64)
        .unwrap_or(0);
    (last + 1).max(now_us)
}

impl<S: SnapshotPayload> Drop for Observations<S> {
    fn drop(&mut self) {
        let mut stores = runtime_stores().lock().unwrap();
        if stores
            .get(&self.runtime_scope)
            .is_some_and(|store| std::ptr::addr_eq(store.as_ptr(), self as *const Self))
        {
            stores.remove(&self.runtime_scope);
        }
        if stores.is_empty() {
            stores.shrink_to_fit();
        }
    }
}

type RuntimeStores = Mutex<HashMap<String, Weak<dyn ReadLog>>>;

fn runtime_stores() -> &'static RuntimeStores {
    static STORES: OnceLock<RuntimeStores> = OnceLock::new();
    STORES.get_or_init(Mutex::default)
}

fn current_runtime_scope() -> String {
    crate::wire::current_dispatch_runtime_scope().unwrap_or_else(|| "legacy".into())
}

fn downcast<S: SnapshotPayload>(store: Arc<dyn ReadLog>) -> Option<Arc<Observations<S>>> {
    let erased: Arc<dyn Any + Send + Sync> = store;
    erased.downcast().ok()
}

pub fn register_runtime_store<S: SnapshotPayload>(store: &Arc<Observations<S>>) {
    let erased: Arc<dyn ReadLog> = store.clone();
    let mut stores = runtime_stores().lock().unwrap();
    stores.retain(|_, store| store.strong_count() > 0);
    stores.insert(store.runtime_scope.clone(), Arc::downgrade(&erased));
}

pub fn current_runtime_store<S: SnapshotPayload>() -> Option<Arc<Observations<S>>> {
    let store = runtime_stores()
        .lock()
        .unwrap()
        .get(&current_runtime_scope())?
        .upgrade()?;
    downcast(store)
}

pub fn retire_runtime_scope(runtime_scope: &str) -> usize {
    let store = runtime_stores()
        .lock()
        .unwrap()
        .remove(runtime_scope)
        .and_then(|store| store.upgrade());
    store.map_or(0, |store| store.clear())
}

/// Every live store. Used and dropped outside the lock: dropping the last
/// handle of one takes it.
fn live_stores() -> Vec<Arc<dyn ReadLog>> {
    let stores = runtime_stores().lock().unwrap();
    stores.values().filter_map(Weak::upgrade).collect()
}

/// The size in pixels a capture of the window has: that of a verified
/// screenshot some session of this process took of it at the same size and
/// display scale. It saves the native code a capture that only measures.
pub fn screenshot_size(pid: i32, window_id: u64, geometry: WindowGeometry) -> Option<(u32, u32)> {
    let stores = live_stores();
    let mut sizes = stores
        .iter()
        .filter_map(|store| store.native_size((pid, window_id), geometry));
    sizes.next()
}

/// Look at the rows of the latest read of a window of `pid` (any window when
/// none is named), whichever session of whichever runtime in this process made
/// it. For native code that addresses an element by window and index and has
/// neither a token nor a runtime.
pub fn with_newest_rows<S: SnapshotPayload, T>(
    pid: i32,
    window_id: Option<u64>,
    look: impl FnOnce(&S) -> Option<T>,
) -> Option<T> {
    let newest = |store: &Observations<S>| {
        let state = store.state();
        let trees = state.windows.iter().filter(|((of, window), _)| {
            *of == pid && window_id.is_none_or(|window_id| window_id == *window)
        });
        trees.filter_map(|(_, tree)| tree.newest).max()
    };
    let (id, store) = live_stores()
        .into_iter()
        .filter_map(downcast::<S>)
        .filter_map(|store| Some((newest(&store)?, store)))
        .max_by_key(|(id, _)| *id)?;
    let state = store.state();
    let (_, rows) = state.live(id)?;
    look(rows)
}
