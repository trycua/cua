// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use crate::element_token::{
    current_snapshots_json, current_snapshots_phrase, format_snapshot_id, parse_token, refusal,
    token_for, CurrentSnapshot, ResolvedElement, TokenOwner, LRU_CAP_PER_PID,
    SESSION_SCOPED_SNAPSHOTS, STALE_TOKEN_ERROR,
};
use crate::protocol::ToolResult;
use std::any::Any;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak};

/// Reserved dispatch argument marking window-relative pixels as native
/// window pixels. Dispatch strips every caller-supplied underscore argument,
/// so only [`crate::tool::ToolRegistry::invoke_with_native_window_pixels`]
/// (an in-process Rust API) can set it.
pub const NATIVE_WINDOW_PIXELS_ARG: &str = "_native_window_pixels";

pub trait SnapshotPayload: Send + Sync + 'static {
    type Element;
    fn len(&self) -> usize;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    fn retain(&self, index: usize) -> Option<Self::Element>;
}

/// Changes made by one window observation, including any token invalidations.
#[derive(Default)]
pub struct SnapshotUpdate {
    pub id: Option<u32>,
    pub refreshed: bool,
    pub invalidated: Vec<u32>,
}

/// Screenshot frame outcome recorded alongside a window snapshot.
#[derive(Clone, Debug, PartialEq)]
pub enum SnapshotFrameInput {
    /// A verified screenshot was delivered at `scale` (native / delivered
    /// image width) with an optional logical window size in points.
    Captured {
        scale: f64,
        window_size: Option<(f64, f64)>,
    },
    /// No screenshot was requested for this read (for example
    /// `include_screenshot: false`). Preserves the prior same-session frame
    /// only when both the prior and current window sizes are known and match
    /// within 0.5 pt.
    Omitted { window_size: Option<(f64, f64)> },
    /// A requested screenshot failed or could not be validated. Never inherits
    /// a prior frame.
    Failed { code: String, timed_out: bool },
}

impl SnapshotFrameInput {
    fn from_optional(scale: Option<f64>, window_size: Option<(f64, f64)>) -> Self {
        match scale {
            Some(scale) => Self::Captured { scale, window_size },
            None => Self::Omitted { window_size },
        }
    }
}

#[derive(Clone, Debug)]
enum SnapshotFrame {
    Captured(ScreenshotFrame),
    Missing(MissingFrame),
}

impl SnapshotFrame {
    fn as_captured(&self) -> Option<ScreenshotFrame> {
        match self {
            Self::Captured(frame) => Some(*frame),
            Self::Missing(_) => None,
        }
    }

    fn is_captured(&self) -> bool {
        matches!(self, Self::Captured(_))
    }
}

struct Snapshot<S> {
    id: u32,
    window_id: u64,
    /// The session whose read published this snapshot. Each session keeps
    /// its own latest snapshot of a window, so another session's read never
    /// retires this one's tokens.
    session: Option<String>,
    frame: SnapshotFrame,
    semantic: bool,
    payload: S,
}

impl<S> Snapshot<S> {
    fn is_for(&self, session: Option<&str>, window_id: u64) -> bool {
        self.session.as_deref() == session && self.window_id == window_id
    }

    fn screenshot(&self, session: Option<&str>) -> Option<ScreenshotContext> {
        let frame = self
            .frame
            .as_captured()
            .filter(|_| self.session.as_deref() == session)?;
        Some(ScreenshotContext {
            snapshot_id: self.id,
            window_id: self.window_id,
            frame_id: frame.frame_id,
            scale: frame.scale,
        })
    }

    fn missing_frame(&self) -> &MissingFrame {
        match &self.frame {
            SnapshotFrame::Missing(why) => why,
            SnapshotFrame::Captured(_) => &MissingFrame::OtherSession,
        }
    }
}

/// The screenshot a snapshot's pixel coordinates refer to.
#[derive(Clone, Copy, Debug)]
struct ScreenshotFrame {
    /// Minted for every new image, so a refresh at an unchanged scale still
    /// retires contexts taken against the image it replaced.
    frame_id: u64,
    scale: f64,
    /// Window size in points when the screenshot was taken. A tree-only read
    /// keeps the screenshot frame only while the window still has this size.
    window_size: Option<(f64, f64)>,
}

impl ScreenshotFrame {
    fn new(scale: f64, window_size: Option<(f64, f64)>) -> Self {
        static NEXT_FRAME_ID: AtomicU64 = AtomicU64::new(1);
        Self {
            frame_id: NEXT_FRAME_ID.fetch_add(1, Ordering::Relaxed),
            scale,
            window_size,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScreenshotContext {
    pub snapshot_id: u32,
    pub window_id: u64,
    pub frame_id: u64,
    pub scale: f64,
}

/// Why a pixel action found no screenshot frame for its window.
#[derive(Clone, Debug, PartialEq, Eq)]
enum MissingFrame {
    /// This pid has no snapshot of the window at all in this runtime.
    WindowNeverRead,
    /// The window's current snapshot carries no screenshot frame: no
    /// screenshot was captured for it, or its size could not be matched to a
    /// prior frame on an omitted-screenshot read.
    NoScreenshot,
    /// The window's latest read omitted a screenshot and the window changed
    /// size since the previous captured frame.
    WindowResized,
    /// The latest requested screenshot failed or could not be validated.
    CaptureFailed { code: String, timed_out: bool },
    /// The current screenshot frame belongs to another session.
    OtherSession,
    /// No window was named and the process's snapshots disagree.
    Ambiguous,
}

impl MissingFrame {
    fn as_str(&self) -> &'static str {
        match self {
            Self::WindowNeverRead => "window_never_read",
            Self::NoScreenshot => "no_screenshot",
            Self::WindowResized => "window_resized",
            Self::CaptureFailed { .. } => "capture_failed",
            Self::OtherSession => "other_session",
            Self::Ambiguous => "ambiguous_window",
        }
    }
}

fn screenshot_context_refusal(
    pid: Option<i32>,
    window_id: Option<u64>,
    why: &MissingFrame,
) -> ToolResult {
    let read = match (pid, window_id) {
        (Some(pid), Some(window_id)) => {
            format!("get_window_state(pid:{pid}, window_id:{window_id})")
        }
        (None, Some(window_id)) => format!("get_window_state(pid, window_id:{window_id})"),
        _ => "get_window_state(pid, window_id)".to_owned(),
    };
    let window = window_id.map_or_else(|| "this window".to_owned(), |id| format!("window {id}"));
    let message = match why {
        MissingFrame::WindowNeverRead => format!(
            "No screenshot of {window} in this session: it has not been read yet. Call {read} \
             and take x,y from that window's own screenshot; pixels read off another window's \
             screenshot do not apply to it. {SESSION_SCOPED_SNAPSHOTS}"
        ),
        MissingFrame::NoScreenshot => format!(
            "No screenshot frame for {window}: its latest read did not include a screenshot \
             and no verified prior screenshot frame is available. Call {read} with the default \
             screenshot and take x,y from that image."
        ),
        MissingFrame::WindowResized => format!(
            "No screenshot frame for {window}: its latest read omitted a screenshot and the \
             window changed size since the last capture. Call {read} with the default screenshot \
             and take x,y from that image."
        ),
        MissingFrame::CaptureFailed { code, timed_out } => {
            if *timed_out {
                format!(
                    "No screenshot frame for {window}: the latest screenshot capture timed out \
                     ({code}). Call {read} with the default screenshot (or a larger \
                     capture_timeout_ms) until screenshot_frame_valid is true, then take x,y \
                     from that image."
                )
            } else {
                format!(
                    "No screenshot frame for {window}: the latest screenshot capture failed \
                     ({code}). Call {read} with the default screenshot until \
                     screenshot_frame_valid is true, then take x,y from that image."
                )
            }
        }
        MissingFrame::OtherSession => format!(
            "The current screenshot of {window} belongs to another session. Call {read} on \
             this connection before using pixels. {SESSION_SCOPED_SNAPSHOTS}"
        ),
        MissingFrame::Ambiguous => format!(
            "Pass window_id: this process has several windows without one shared screenshot \
             frame. Then call {read} if that window has no screenshot yet."
        ),
    };
    let mut structured = serde_json::json!({
        "code": "screenshot_context_missing",
        "effect": "refused",
        "reason": why.as_str(),
        "pid": pid,
        "window_id": window_id,
    });
    if let MissingFrame::CaptureFailed { code, timed_out } = why {
        structured["capture_error_code"] = serde_json::json!(code);
        structured["capture_timed_out"] = serde_json::json!(timed_out);
    }
    if matches!(
        why,
        MissingFrame::WindowNeverRead | MissingFrame::OtherSession
    ) {
        structured["hint"] = serde_json::json!(SESSION_SCOPED_SNAPSHOTS);
    }
    ToolResult::error(message).with_structured(structured)
}

fn stale_token_refusal(pid: i32, current: &[CurrentSnapshot]) -> ToolResult {
    let message = if current.is_empty() {
        format!(
            "{STALE_TOKEN_ERROR}; pid {pid} has no current snapshot in this session. \
             {SESSION_SCOPED_SNAPSHOTS}"
        )
    } else {
        format!(
            "{STALE_TOKEN_ERROR}; {}",
            current_snapshots_phrase(pid, current)
        )
    };
    ToolResult::error(message.clone()).with_structured(serde_json::json!({
        "status": "refused",
        "refusal": { "code": "stale_element_token", "message": message },
        "current_snapshots": current_snapshots_json(current),
    }))
}

/// Why a bare row number did not resolve to exactly one read.
enum RowMiss<'a, S> {
    /// No snapshot of the window (and no single snapshot of the process).
    NoSnapshot,
    /// This caller has read the window again since, so the row no longer names
    /// the read it was printed in.
    Reread(&'a Snapshot<S>),
    /// This caller has not read the window in this session, so no read of
    /// theirs is behind the row.
    NotRead(&'a Snapshot<S>),
    /// This caller read the window once, but a later read (theirs or another
    /// caller's) replaced the snapshot that printed the row.
    Replaced(&'a Snapshot<S>),
    /// Several windows, none named.
    Ambiguous,
}

/// Why a bare row number could not be attributed to a read of this caller's.
impl<S> RowMiss<'_, S> {
    fn as_str(&self) -> &'static str {
        match self {
            Self::NoSnapshot => "no_current_snapshot",
            Self::Reread(_) => "stale_bare_row",
            Self::NotRead(_) => "unattributed_bare_row",
            Self::Replaced(_) => "stale_bare_row",
            Self::Ambiguous => "ambiguous_window",
        }
    }

    fn snapshot(&self) -> Option<&Snapshot<S>> {
        match self {
            Self::Reread(snapshot) | Self::NotRead(snapshot) | Self::Replaced(snapshot) => {
                Some(snapshot)
            }
            Self::NoSnapshot | Self::Ambiguous => None,
        }
    }
}

/// The snapshot a bare row number refers to: the snapshot this caller's single
/// read of the window printed, which must still be the window's current one.
///
/// A bare row number carries no snapshot id, so the only read it can honestly
/// name is one the caller made and that nothing has since replaced. Every other
/// case is refused, because the alternative is acting on whatever element now
/// occupies that row — a different element, reported as a success. The caller
/// recovers by passing the full `s<id>:<row>` token it needs to be exact.
fn row_snapshot<'a, S: SnapshotPayload>(
    pid: i32,
    lane: &'a [Snapshot<S>],
    reads: &HashMap<(String, i32, u64), ReadRecord>,
    session: Option<&str>,
    window_id: Option<u64>,
) -> Result<&'a Snapshot<S>, RowMiss<'a, S>> {
    let reader = session.unwrap_or_default().to_owned();
    let attribution = |snapshot: &'a Snapshot<S>| {
        match reads.get(&(reader.clone(), pid, snapshot.window_id)) {
            // One read, and it printed the snapshot that is current now: the
            // row can only be a row of that read.
            Some(read) if read.reads == 1 && read.snapshot_id == snapshot.id => Ok(snapshot),
            // Read more than once: rows from the earlier read are gone.
            Some(read) if read.reads > 1 => Err(RowMiss::Reread(snapshot)),
            // One read, but a later one replaced its snapshot.
            Some(_) => Err(RowMiss::Replaced(snapshot)),
            None => Err(RowMiss::NotRead(snapshot)),
        }
    };
    let own: Vec<&Snapshot<S>> = lane
        .iter()
        .filter(|snapshot| snapshot.session.as_deref() == session)
        .collect();
    // Only another session read the window: no read of this caller's is
    // behind the row, and the refusal names that session's full token.
    let not_read = |snapshot: &'a Snapshot<S>| Err(RowMiss::NotRead(snapshot));
    match window_id {
        Some(window_id) => match own.iter().find(|snapshot| snapshot.window_id == window_id) {
            Some(snapshot) => attribution(snapshot),
            None => lane
                .iter()
                .find(|snapshot| snapshot.window_id == window_id)
                .map_or(Err(RowMiss::NoSnapshot), not_read),
        },
        None => match (own.as_slice(), lane) {
            ([only], _) => attribution(only),
            ([], [only]) => not_read(only),
            ([], []) => Err(RowMiss::NoSnapshot),
            _ => Err(RowMiss::Ambiguous),
        },
    }
}

/// The refusal for a bare row number that cannot name exactly one read.
fn row_refusal<S: SnapshotPayload>(
    pid: i32,
    row: usize,
    lane: &[&Snapshot<S>],
    miss: RowMiss<'_, S>,
) -> ToolResult {
    let reason = miss.as_str();
    let window = miss.snapshot().map(|snapshot| snapshot.window_id);
    let message = match (&miss, window) {
        (RowMiss::Reread(snapshot) | RowMiss::Replaced(snapshot), Some(window)) => {
            let token = token_for(snapshot.id, row);
            format!(
                "element_token \"{row}\" is a bare row number, and it no longer names the \
                     read it was printed in: window {window} has been read again since, and \
                     rows belong to the read that printed them. Acting on it would mean acting \
                     on whatever element now sits at row [{row}], which may not be the element \
                     you selected. Pass the full token from the read you mean (\"{token}\" is \
                     row [{row}] of the current snapshot), or re-read and use a row the new \
                     tree prints."
            )
        }
        (RowMiss::NotRead(snapshot), Some(window)) => format!(
            "element_token \"{row}\" is a bare row number, and this session has not read \
                 window {window}: a row number names a row of a read you made, and there is none \
                 behind it. Pass the full token from the read you mean (\"{}\" is row [{row}] of \
                 the current snapshot), or call get_window_state and use a row it prints.",
            token_for(snapshot.id, row)
        ),
        (RowMiss::Ambiguous, _) => format!(
            "element_token \"{row}\" is a row number, not a token. Pass the full token, \
                 <snapshot_id>:{row}: {}; or add window_id.",
            lane.iter()
                .map(|snapshot| format!(
                    "\"{}\" (window {})",
                    token_for(snapshot.id, row),
                    snapshot.window_id
                ))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        _ => format!(
            "element_token \"{row}\" is a row number, and pid {pid} has no current \
             snapshot. Call get_window_state, then pass \"<snapshot_id>:{row}\"."
        ),
    };
    let mut error = ToolResult::error(message.clone()).with_structured(serde_json::json!({
        "status": "refused",
        "refusal": { "code": "invalid_element_token", "message": message },
        "code": "invalid_element_token",
        "reason": reason,
        "pid": pid,
        "window_id": window,
    }));
    if let (Some(snapshot), Some(structured)) = (miss.snapshot(), error.structured_content.as_mut())
    {
        structured["current_snapshot"] = format_snapshot_id(snapshot.id).into();
    }
    error
}

fn invalid_token_refusal<S>(token: &str, lane: &[&Snapshot<S>]) -> ToolResult {
    let example = lane.last().map_or_else(
        || "s0000002a:11".to_owned(),
        |snapshot| token_for(snapshot.id, 11),
    );
    refusal(
        "invalid_element_token",
        format!(
            "element_token \"{token}\" has invalid format: use <snapshot_id>:<row>, e.g. \
             \"{example}\" for row [11] of the read whose snapshot_id is {}.",
            example.split(':').next().unwrap_or_default()
        ),
    )
}

fn non_string_token_refusal<S>(value: &serde_json::Value, lane: &[&Snapshot<S>]) -> ToolResult {
    let kind = match value {
        serde_json::Value::Bool(_) => "a boolean",
        serde_json::Value::Number(_) => "a number",
        serde_json::Value::Array(_) => "an array",
        _ => "an object",
    };
    let example = lane.last().map_or_else(
        || "s0000002a:11".to_owned(),
        |snapshot| token_for(snapshot.id, 11),
    );
    refusal(
        "invalid_element_token",
        format!(
            "element_token must be a string, not {kind} ({value}): pass it exactly as \
             get_window_state returned it, e.g. \"{example}\" for row [11] of the read whose \
             snapshot_id is {}.",
            example.split(':').next().unwrap_or_default()
        ),
    )
}

fn out_of_range_refusal<S: SnapshotPayload>(snapshot: &Snapshot<S>, row: usize) -> ToolResult {
    let snapshot_id = format_snapshot_id(snapshot.id);
    let rows = match snapshot.payload.len() {
        0 => "no rows".to_owned(),
        n => format!("rows [0] to [{}] only", n - 1),
    };
    refusal(
        "invalid_element_token",
        format!(
            "element_token {snapshot_id}:{row} is out of range: snapshot {snapshot_id} has \
             {rows} ({} element(s)). Row numbers belong to one read: a read with a smaller \
             max_elements, max_depth or another query can stop before row [{row}]. Use a row \
             printed in {snapshot_id}, or re-read with a larger max_elements (or a query that \
             matches the target) and use that read's rows.",
            snapshot.payload.len()
        ),
    )
}

/// How many retired snapshot ids a runtime remembers, so a refusal for a token
/// whose snapshot is gone can still name the process (and so the current
/// snapshots) it belonged to.
const RETIRED_MEMORY: usize = 256;

/// What one caller's reads of one window looked like.
#[derive(Clone, Copy, Debug)]
struct ReadRecord {
    /// The snapshot the caller's most recent read of the window printed.
    snapshot_id: u32,
    /// How many reads of the window printed rows for this caller.
    reads: u32,
}

/// Everything one runtime remembers about published snapshots.
struct SnapshotState<S> {
    lanes: HashMap<i32, Vec<Snapshot<S>>>,
    /// Element reads a caller has made of a window: `(session, pid, window)`
    /// -> how many reads printed rows. A bare row number names a read only
    /// while its caller has read that window exactly once, because a second
    /// read can put a different element at the same row. The count outlives
    /// eviction, so the caller's *second* read is what stops a row from the
    /// first being re-pointed.
    reads: HashMap<(String, i32, u64), ReadRecord>,
    /// Recently retired snapshot ids with the pid that minted them, oldest
    /// first. This is what lets a token-only call learn whose snapshots
    /// replaced the one it named.
    retired: VecDeque<(u32, i32)>,
}

impl<S> SnapshotState<S> {
    fn new() -> Self {
        Self {
            lanes: HashMap::new(),
            reads: HashMap::new(),
            retired: VecDeque::new(),
        }
    }

    fn lane(&self, pid: i32) -> &[Snapshot<S>] {
        self.lanes.get(&pid).map(Vec::as_slice).unwrap_or_default()
    }

    /// The snapshots `session` published for `pid`, oldest first.
    fn session_lane(&self, pid: i32, session: Option<&str>) -> Vec<&Snapshot<S>> {
        self.lane(pid)
            .iter()
            .filter(|snapshot| snapshot.session.as_deref() == session)
            .collect()
    }

    /// `session`'s current snapshot of the window.
    fn snapshot_mut(
        &mut self,
        pid: i32,
        window_id: u64,
        session: Option<&str>,
    ) -> Option<&mut Snapshot<S>> {
        self.lanes
            .get_mut(&pid)?
            .iter_mut()
            .find(|snapshot| snapshot.is_for(session, window_id))
    }

    fn remember_retired(&mut self, pid: i32, ids: impl IntoIterator<Item = u32>) {
        for id in ids {
            if self.retired.len() == RETIRED_MEMORY {
                self.retired.pop_front();
            }
            self.retired.push_back((id, pid));
        }
    }

    /// The current snapshots `session` holds for `pid`, in the shape every
    /// stale refusal reports. Another session's snapshots are left out: their
    /// tokens are not the caller's to switch to.
    fn current_snapshots(&self, pid: i32, session: Option<&str>) -> Vec<CurrentSnapshot> {
        self.session_lane(pid, session)
            .into_iter()
            .map(|snapshot| CurrentSnapshot {
                snapshot_id: format_snapshot_id(snapshot.id),
                window_id: snapshot.window_id,
            })
            .collect()
    }

    /// The pid a snapshot id was minted for, while that snapshot is current.
    fn pid_of_current(&self, snapshot_id: u32) -> Option<i32> {
        self.lanes
            .iter()
            .find(|(_, lane)| lane.iter().any(|snapshot| snapshot.id == snapshot_id))
            .map(|(pid, _)| *pid)
    }

    /// The pid a snapshot id was minted for, including ids retired earlier.
    fn pid_of(&self, snapshot_id: u32) -> Option<i32> {
        self.pid_of_current(snapshot_id).or_else(|| {
            self.retired
                .iter()
                .rev()
                .find(|(id, _)| *id == snapshot_id)
                .map(|(_, pid)| *pid)
        })
    }
}

pub struct SnapshotStore<S: SnapshotPayload> {
    runtime_scope: String,
    inner: Mutex<SnapshotState<S>>,
    window_owner: RwLock<Option<WindowOwnerResolver>>,
}

/// Maps a window id to the window that owns it (a dialog's owner, a sheet's
/// parent), or `None` for a window nothing owns. The platform adapter
/// supplies it; the core only walks the chain.
pub type WindowOwnerResolver = Arc<dyn Fn(u64) -> Option<u64> + Send + Sync>;

/// Longest owner chain followed when deciding whether a window is owned by a
/// snapshot's window (dialog over dialog over main window).
const MAX_OWNER_DEPTH: usize = 8;

impl<S: SnapshotPayload> SnapshotStore<S> {
    pub fn new() -> Self {
        Self {
            runtime_scope: current_runtime_scope(),
            inner: Mutex::new(SnapshotState::new()),
            window_owner: RwLock::new(None),
        }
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

    /// Publish the latest runtime-owned snapshot and its screenshot coordinate frame,
    /// returning its id and the ids of the snapshots it replaced or evicted.
    ///
    /// `screenshot_scale` is the native-image-width / delivered-image-width ratio.
    /// A `None` scale deliberately records that the latest observation did not
    /// deliver an actionable screenshot. Publications completing after their
    /// owning session ended are discarded instead of resurrecting retired state.
    pub fn publish_for_session(
        &self,
        pid: i32,
        window_id: u64,
        payload: S,
        session: Option<&str>,
        screenshot_scale: Option<f64>,
    ) -> Option<(u32, Vec<u32>)> {
        Some(Self::replace_snapshot(
            self.lock_session(session)?,
            pid,
            window_id,
            payload,
            session,
            SnapshotFrameInput::from_optional(screenshot_scale, None),
            true,
        ))
    }

    /// [`Self::publish_for_session`] that also records the window's size in
    /// points (`window_size`), so later reads can tell whether the screenshot
    /// frame still applies.
    ///
    /// * With a `screenshot_scale`, the size is stored with the new frame.
    /// * Without one (a tree-only read), the new snapshot keeps the replaced
    ///   snapshot's screenshot frame when that frame belongs to the same
    ///   session and was taken at the same window size. Window-relative pixels
    ///   off that screenshot still land where they did, so a pixel action
    ///   after a tree-only re-read is not refused. A resized window, an
    ///   unknown size or another session's frame retires the frame as before.
    pub fn publish_sized_for_session(
        &self,
        pid: i32,
        window_id: u64,
        payload: S,
        session: Option<&str>,
        screenshot_scale: Option<f64>,
        window_size: Option<(f64, f64)>,
    ) -> Option<(u32, Vec<u32>)> {
        Some(Self::replace_snapshot(
            self.lock_session(session)?,
            pid,
            window_id,
            payload,
            session,
            SnapshotFrameInput::from_optional(screenshot_scale, window_size),
            true,
        ))
    }

    fn lock_session(
        &self,
        session: Option<&str>,
    ) -> Option<std::sync::MutexGuard<'_, SnapshotState<S>>> {
        let inner = self.inner.lock().unwrap();
        (!session.is_some_and(crate::session::is_session_ended)).then_some(inner)
    }

    /// Publish a walk, refresh a screenshot in place, record a failed capture,
    /// or record a first capture. Choose while holding the lane lock so a
    /// concurrent tree publication cannot be replaced by an empty capture
    /// between checks.
    pub(crate) fn record_read(
        &self,
        pid: i32,
        window_id: u64,
        session: Option<&str>,
        tree: Option<S>,
        frame: SnapshotFrameInput,
    ) -> SnapshotUpdate
    where
        S: Default,
    {
        if tree.is_none() && matches!(frame, SnapshotFrameInput::Omitted { .. }) {
            return SnapshotUpdate::default();
        }
        let Some(mut inner) = self.lock_session(session) else {
            return SnapshotUpdate::default();
        };
        if tree.is_none() {
            match &frame {
                SnapshotFrameInput::Captured { scale, window_size } => {
                    if let Some(snapshot) = inner
                        .snapshot_mut(pid, window_id, session)
                        .filter(|s| s.semantic && !s.payload.is_empty())
                    {
                        snapshot.frame =
                            SnapshotFrame::Captured(ScreenshotFrame::new(*scale, *window_size));
                        return SnapshotUpdate {
                            id: Some(snapshot.id),
                            refreshed: true,
                            invalidated: Vec::new(),
                        };
                    }
                }
                SnapshotFrameInput::Failed { code, timed_out } => {
                    if let Some(snapshot) = inner.snapshot_mut(pid, window_id, session) {
                        snapshot.frame = SnapshotFrame::Missing(MissingFrame::CaptureFailed {
                            code: code.clone(),
                            timed_out: *timed_out,
                        });
                    }
                    return SnapshotUpdate::default();
                }
                SnapshotFrameInput::Omitted { .. } => unreachable!(),
            }
        }
        let semantic = tree.is_some();
        let (id, invalidated) = Self::replace_snapshot(
            inner,
            pid,
            window_id,
            tree.unwrap_or_default(),
            session,
            frame,
            semantic,
        );
        SnapshotUpdate {
            id: Some(id),
            refreshed: false,
            invalidated,
        }
    }

    /// Publish screenshot/capture state without claiming that an accessibility
    /// walk has completed for this window.
    pub fn publish_capture_for_session(
        &self,
        pid: i32,
        window_id: u64,
        payload: S,
        session: Option<&str>,
        screenshot_scale: Option<f64>,
    ) -> Option<(u32, Vec<u32>)> {
        Some(Self::replace_snapshot(
            self.lock_session(session)?,
            pid,
            window_id,
            payload,
            session,
            SnapshotFrameInput::from_optional(screenshot_scale, None),
            false,
        ))
    }

    fn replace_snapshot(
        mut inner: std::sync::MutexGuard<'_, SnapshotState<S>>,
        pid: i32,
        window_id: u64,
        payload: S,
        session: Option<&str>,
        frame_input: SnapshotFrameInput,
        semantic: bool,
    ) -> (u32, Vec<u32>) {
        let (id, retired, invalidated) = {
            // The new snapshot replaces this session's current one of the
            // window, so the lane borrow has to end before the bookkeeping
            // below. Other sessions' snapshots of the window stay current.
            let (id, retired_here) = {
                let lane = inner.lanes.entry(pid).or_default();
                let mut retired = Vec::new();
                if let Some(position) = lane
                    .iter()
                    .position(|entry| entry.is_for(session, window_id))
                {
                    retired.push(lane.remove(position));
                }
                // A new screenshot brings its own frame. A tree-only read
                // (`Omitted`) keeps the replaced snapshot's frame, and its
                // frame id, while the window keeps its size: it is the same
                // image. A `Failed` capture never inherits a prior frame.
                let frame = match frame_input {
                    SnapshotFrameInput::Captured { scale, window_size } => {
                        SnapshotFrame::Captured(ScreenshotFrame::new(scale, window_size))
                    }
                    SnapshotFrameInput::Omitted { window_size } => match (
                        retired
                            .first()
                            .and_then(|previous| previous.frame.as_captured()),
                        window_size,
                    ) {
                        (Some(previous), Some(now)) => match previous.window_size {
                            Some(then)
                                if (then.0 - now.0).abs() < 0.5 && (then.1 - now.1).abs() < 0.5 =>
                            {
                                SnapshotFrame::Captured(previous)
                            }
                            Some(_) => SnapshotFrame::Missing(MissingFrame::WindowResized),
                            None => SnapshotFrame::Missing(MissingFrame::NoScreenshot),
                        },
                        _ => SnapshotFrame::Missing(MissingFrame::NoScreenshot),
                    },
                    SnapshotFrameInput::Failed { code, timed_out } => {
                        SnapshotFrame::Missing(MissingFrame::CaptureFailed { code, timed_out })
                    }
                };
                let owned = |entry: &Snapshot<S>| entry.session.as_deref() == session;
                if lane.iter().filter(|entry| owned(entry)).count() == LRU_CAP_PER_PID {
                    if let Some(oldest) = lane.iter().position(owned) {
                        retired.push(lane.remove(oldest));
                    }
                }
                let id = crate::element_token::mint_snapshot_id();
                lane.push(Snapshot {
                    id,
                    window_id,
                    session: session.map(str::to_owned),
                    frame,
                    semantic,
                    payload,
                });
                (id, retired)
            };
            let invalidated: Vec<u32> = retired_here.iter().map(|snapshot| snapshot.id).collect();
            inner.remember_retired(pid, invalidated.iter().copied());
            // Only a read that printed rows can leave a bare row number
            // behind, so only those count. A screenshot-only capture mints no
            // rows, and a screenshot-only refresh keeps the snapshot (and so
            // its rows) in place without publishing at all.
            if semantic {
                let read = inner
                    .reads
                    .entry((session.unwrap_or_default().to_owned(), pid, window_id))
                    .or_insert(ReadRecord {
                        snapshot_id: id,
                        reads: 0,
                    });
                read.snapshot_id = id;
                read.reads = read.reads.saturating_add(1);
            }
            (id, retired_here, invalidated)
        };
        drop(inner);
        drop(retired);
        (id, invalidated)
    }

    /// Resolve the screenshot transform from the same authoritative latest
    /// snapshot used for element tokens. Without a window, every snapshot of
    /// the process must agree on one transform owned by this session.
    pub fn screenshot_context(
        &self,
        pid: i32,
        window_id: Option<u64>,
        session: Option<&str>,
    ) -> Result<ScreenshotContext, ToolResult> {
        let inner = self.inner.lock().unwrap();
        let lane = inner.session_lane(pid, session);
        match window_id {
            Some(window_id) => {
                let Some(snapshot) = lane.iter().find(|snapshot| snapshot.window_id == window_id)
                else {
                    let others_have_one = inner.lane(pid).iter().any(|snapshot| {
                        snapshot.window_id == window_id && snapshot.frame.is_captured()
                    });
                    let why = if others_have_one {
                        MissingFrame::OtherSession
                    } else {
                        MissingFrame::WindowNeverRead
                    };
                    return Err(screenshot_context_refusal(Some(pid), Some(window_id), &why));
                };
                snapshot.screenshot(session).ok_or_else(|| {
                    screenshot_context_refusal(Some(pid), Some(window_id), snapshot.missing_frame())
                })
            }
            None => {
                let mut contexts = lane.iter().map(|snapshot| snapshot.screenshot(session));
                contexts
                    .next()
                    .flatten()
                    .filter(|first| {
                        contexts.all(|context| {
                            context
                                .is_some_and(|context| (context.scale - first.scale).abs() < 1e-9)
                        })
                    })
                    .ok_or_else(|| {
                        let why = match lane.as_slice() {
                            [] => MissingFrame::WindowNeverRead,
                            [only] => only.missing_frame().clone(),
                            _ => MissingFrame::Ambiguous,
                        };
                        screenshot_context_refusal(Some(pid), None, &why)
                    })
            }
        }
    }

    /// The native-image / delivered-image scale for a window-relative pixel
    /// action: 1.0 for a trusted in-process call whose pixels are already
    /// native ([`NATIVE_WINDOW_PIXELS_ARG`]), otherwise the scale of the
    /// session's current screenshot of the window (refused without one).
    pub fn screenshot_scale(
        &self,
        pid: i32,
        window_id: Option<u64>,
        args: &serde_json::Value,
    ) -> Result<f64, ToolResult> {
        if args.get(NATIVE_WINDOW_PIXELS_ARG) == Some(&serde_json::Value::Bool(true)) {
            return Ok(1.0);
        }
        self.screenshot_context(
            pid,
            window_id,
            args.get("_session_id").and_then(serde_json::Value::as_str),
        )
        .map(|context| context.scale)
    }

    pub fn retire_session_screenshots(&self, session: &str) -> usize {
        let retired = {
            let mut inner = self.inner.lock().unwrap();
            let mut retired = Vec::new();
            let mut retired_ids: Vec<(i32, u32)> = Vec::new();
            for (pid, lane) in inner.lanes.iter_mut() {
                let (owned, kept) = std::mem::take(lane)
                    .into_iter()
                    .partition(|snapshot| snapshot.session.as_deref() == Some(session));
                *lane = kept;
                retired_ids.extend(owned.iter().map(|snapshot| (*pid, snapshot.id)));
                retired.extend::<Vec<_>>(owned);
            }
            inner.lanes.retain(|_, lane| !lane.is_empty());
            for (pid, id) in retired_ids {
                inner.remember_retired(pid, [id]);
            }
            retired
        };
        let count = retired.len();
        drop(retired);
        count
    }

    pub fn window_for_snapshot(&self, pid: i32, snapshot_id: u32) -> Option<u64> {
        self.inner
            .lock()
            .unwrap()
            .lanes
            .get(&pid)?
            .iter()
            .find(|entry| entry.id == snapshot_id)
            .map(|entry| entry.window_id)
    }

    /// Whether this runtime has already published any snapshot for the window.
    pub fn contains_window(&self, pid: i32, window_id: u64) -> bool {
        self.inner
            .lock()
            .unwrap()
            .lanes
            .get(&pid)
            .is_some_and(|lane| lane.iter().any(|entry| entry.window_id == window_id))
    }

    /// Whether an accessibility/semantic snapshot has been published for the
    /// window. Screenshot-only previews deliberately do not satisfy this.
    pub fn contains_semantic_window(&self, pid: i32, window_id: u64) -> bool {
        self.inner
            .lock()
            .unwrap()
            .lanes
            .get(&pid)
            .is_some_and(|lane| {
                lane.iter()
                    .any(|entry| entry.window_id == window_id && entry.semantic)
            })
    }

    /// The pid an `element_token` was minted for, found without the caller
    /// naming it. Snapshot ids are unique per runtime, so a token alone names
    /// its snapshot, window and process. `None` when the token is absent,
    /// malformed, or no longer current; callers then fall back to the
    /// ordinary missing-`pid` error.
    pub fn pid_for_token(&self, args: &serde_json::Value) -> Option<i32> {
        let token = args.get("element_token")?.as_str()?;
        let (snapshot_id, _) = parse_token(token)?;
        self.inner.lock().unwrap().pid_of_current(snapshot_id)
    }

    /// The `(pid, window_id)` a live `element_token` was minted for. `None`
    /// when the token is absent, malformed, or no longer current.
    pub fn window_for_token(&self, args: &serde_json::Value) -> Option<(i32, u64)> {
        let token = args.get("element_token")?.as_str()?;
        let (snapshot_id, _) = parse_token(token)?;
        let inner = self.inner.lock().unwrap();
        let pid = inner.pid_of_current(snapshot_id)?;
        let window_id = inner
            .lanes
            .get(&pid)?
            .iter()
            .find(|entry| entry.id == snapshot_id)?
            .window_id;
        Some((pid, window_id))
    }

    /// Who a call's `element_token` belonged to, and that process's current
    /// snapshots, for the refusal [`crate::element_token::fill_pid_from_token`]
    /// reports when the token is gone.
    ///
    /// The pid is looked up for retired snapshots too, so a token one read
    /// behind still names the process and the refusal can say what replaced it.
    /// A token this runtime never minted — or one whose retirement has aged out
    /// of [`RETIRED_MEMORY`] — is reported as unattributed rather than guessed.
    pub fn token_owner(&self, args: &serde_json::Value) -> TokenOwner {
        let Some((snapshot_id, _)) = args
            .get("element_token")
            .and_then(serde_json::Value::as_str)
            .and_then(parse_token)
        else {
            return TokenOwner::default();
        };
        let inner = self.inner.lock().unwrap();
        let Some(pid) = inner.pid_of(snapshot_id) else {
            return TokenOwner::default();
        };
        let session = args.get("_session_id").and_then(serde_json::Value::as_str);
        TokenOwner {
            pid: Some(pid),
            current: inner.current_snapshots(pid, session),
            live: inner.pid_of_current(snapshot_id).is_some(),
        }
    }

    /// An explicit PID wins. Otherwise validate the token in the same
    /// runtime and return the same stale-snapshot evidence as the tool guard.
    pub fn target_pid(&self, args: &serde_json::Value) -> Result<i32, ToolResult> {
        use crate::tool_args::ArgsExt;
        if !args["pid"].is_null() {
            return args.require_i32("pid");
        }
        crate::element_token::token_target_pid(args, |args| self.token_owner(args))?
            .ok_or_else(|| ToolResult::error("Missing required integer field: pid. Pass pid, or pass an element_token from the current get_window_state (a token names its own pid)."))
    }

    pub fn token_pid_resolver(self: &Arc<Self>) -> crate::window_target::TokenPidResolver {
        let store = self.clone();
        Arc::new(move |args| store.token_owner(args))
    }

    pub fn snapshot_window_resolver(
        self: &Arc<Self>,
    ) -> crate::window_target::SnapshotWindowResolver {
        let store = self.clone();
        Arc::new(move |pid, handle| {
            let id = crate::element_token::parse_snapshot_handle(handle)?;
            store.window_for_snapshot(i32::try_from(pid).ok()?, id)
        })
    }

    pub fn resolve(
        &self,
        pid: i32,
        args: &serde_json::Value,
    ) -> Result<ResolvedElement<S::Element>, ToolResult> {
        let token_value = match args.get("element_token") {
            None | Some(serde_json::Value::Null) => return Ok(ResolvedElement::None),
            Some(value) => value,
        };
        let window_arg = args["window_id"].as_u64();
        let session = args.get("_session_id").and_then(serde_json::Value::as_str);
        let inner = self.inner.lock().unwrap();
        // The snapshots a refusal suggests: the caller's own, else any.
        let lane = || match inner.session_lane(pid, session) {
            own if own.is_empty() => inner.lane(pid).iter().collect(),
            own => own,
        };
        // A token that is not a string (the row sent as the number `39`, an
        // object) is refused, not read as "no token": an untargeted fallback
        // would then act on whatever holds focus and report success.
        let Some(token) = token_value.as_str() else {
            return Err(non_string_token_refusal(token_value, &lane()));
        };
        let (snapshot, element_index) = match parse_token(token) {
            // A full token names its snapshot by id, whichever session read it.
            Some((snapshot_id, element_index)) => {
                let Some(snapshot) = inner
                    .lane(pid)
                    .iter()
                    .find(|snapshot| snapshot.id == snapshot_id)
                else {
                    return Err(stale_token_refusal(
                        pid,
                        &inner.current_snapshots(pid, session),
                    ));
                };
                (snapshot, element_index)
            }
            // A bare row number ("11") is the `[11]` of a markdown read. It
            // carries no snapshot id, so it names a read only while that read
            // is still the window's only one; a re-read retires the tree the
            // number came from and the number is refused rather than re-pointed
            // at whatever row [11] now holds.
            None => match token.trim().parse::<usize>() {
                Ok(row) => {
                    match row_snapshot(pid, inner.lane(pid), &inner.reads, session, window_arg) {
                        Ok(snapshot) => (snapshot, row),
                        Err(miss) => return Err(row_refusal(pid, row, &lane(), miss)),
                    }
                }
                Err(_) => return Err(invalid_token_refusal(token, &lane())),
            },
        };
        // A token from a window's snapshot also names that window's own
        // dialogs: the dialog's elements live in the owner's tree, so the
        // owner stays the delivery window and the dialog's window_id is accepted.
        if let Some(window_id) =
            window_arg.filter(|id| !self.window_is_or_owned_by(*id, snapshot.window_id))
        {
            let owner = snapshot.window_id;
            let message = format!(
                "element_token {token} was read from window_id {owner} but this call names \
                 window_id {window_id}, which is not that window or a dialog it owns. Retry \
                 with window_id {owner} (or omit window_id), or call get_window_state with \
                 window_id {window_id} and use the element_token it returns."
            );
            return Err(refusal("conflicting_element_target", message));
        }
        let element = snapshot
            .payload
            .retain(element_index)
            .ok_or_else(|| out_of_range_refusal(snapshot, element_index))?;
        Ok(ResolvedElement::Element {
            window_id: snapshot.window_id,
            element_index,
            element,
        })
    }

    /// Drop `session`'s current snapshot of the window, returning its id.
    /// Other sessions' snapshots of the window stay current.
    pub fn remove(&self, pid: i32, window_id: u64, session: Option<&str>) -> Option<u32> {
        let retired = {
            let mut inner = self.inner.lock().unwrap();
            let removed = inner.lanes.get_mut(&pid).and_then(|lane| {
                let position = lane
                    .iter()
                    .position(|entry| entry.is_for(session, window_id))?;
                Some(lane.remove(position))
            });
            let id = removed.as_ref().map(|snapshot| snapshot.id);
            if let Some(id) = id {
                inner.remember_retired(pid, [id]);
            }
            removed
        };
        retired.map(|snapshot| snapshot.id)
    }

    pub fn clear(&self) -> usize {
        let retired = {
            let mut inner = self.inner.lock().unwrap();
            let lanes = std::mem::take(&mut inner.lanes);
            inner.reads.clear();
            inner.retired.clear();
            lanes
        };
        let count = retired.len();
        drop(retired);
        count
    }
}

impl<S: SnapshotPayload> Drop for SnapshotStore<S> {
    fn drop(&mut self) {
        let mut caches = runtime_stores().lock().unwrap();
        if caches
            .get(&self.runtime_scope)
            .is_some_and(|cache| std::ptr::addr_eq(cache.as_ptr(), self as *const Self))
        {
            caches.remove(&self.runtime_scope);
        }
        if caches.is_empty() {
            caches.shrink_to_fit();
        }
    }
}

impl<S: SnapshotPayload> Default for SnapshotStore<S> {
    fn default() -> Self {
        Self::new()
    }
}

trait RuntimeStore: Any + Send + Sync {
    fn clear(&self) -> usize;
}

impl<S: SnapshotPayload> RuntimeStore for SnapshotStore<S> {
    fn clear(&self) -> usize {
        self.clear()
    }
}

fn runtime_stores() -> &'static Mutex<HashMap<String, Weak<dyn RuntimeStore>>> {
    static STORES: OnceLock<Mutex<HashMap<String, Weak<dyn RuntimeStore>>>> = OnceLock::new();
    STORES.get_or_init(|| Mutex::new(HashMap::new()))
}

fn current_runtime_scope() -> String {
    crate::tool::current_dispatch_runtime_scope().unwrap_or_else(|| "legacy".into())
}

pub fn register_runtime_store<S: SnapshotPayload>(cache: &Arc<SnapshotStore<S>>) {
    let erased: Arc<dyn RuntimeStore> = cache.clone();
    let mut caches = runtime_stores().lock().unwrap();
    caches.retain(|_, cache| cache.strong_count() > 0);
    caches.insert(cache.runtime_scope.clone(), Arc::downgrade(&erased));
}

pub fn current_runtime_store<S: SnapshotPayload>() -> Option<Arc<SnapshotStore<S>>> {
    let cache = runtime_stores()
        .lock()
        .unwrap()
        .get(&current_runtime_scope())?
        .upgrade()?;
    let erased: Arc<dyn Any + Send + Sync> = cache;
    erased.downcast().ok()
}

pub fn retire_runtime_scope(runtime_scope: &str) -> usize {
    let cache = runtime_stores()
        .lock()
        .unwrap()
        .remove(runtime_scope)
        .and_then(|cache| cache.upgrade());
    cache.map_or(0, |cache| cache.clear())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::element_token::token_for;
    use crate::snapshot_test_support::Payload;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn pid_for_token_finds_the_owning_process() {
        let cache = SnapshotStore::new();
        let id = cache.publish(42, 7, Payload(vec![10, 20]));
        cache.publish(43, 8, Payload(vec![1]));
        let args = serde_json::json!({ "element_token": token_for(id, 1) });
        assert_eq!(cache.pid_for_token(&args), Some(42));
        assert_eq!(cache.pid_for_token(&serde_json::json!({})), None);
        let unknown = serde_json::json!({ "element_token": token_for(id + 1000, 0) });
        assert_eq!(cache.pid_for_token(&unknown), None);
    }

    #[test]
    fn all_entry_points_use_the_same_snapshot_and_retire_it_together() {
        crate::tool::with_runtime_scope("target-resolution-test".into(), || {
            use crate::recording::recorded_element;
            let store = crate::snapshot_test_support::cache();
            let id = store.publish(42, 7, Payload(vec![3, 5]));
            let args = serde_json::json!({"element_token": token_for(id, 1)});
            let handle = format_snapshot_id(id);
            let owner = store.token_pid_resolver();
            let window = store.snapshot_window_resolver();
            assert_eq!(window(42, &handle), Some(7));
            assert_eq!(store.target_pid(&args).unwrap(), 42);
            assert!(owner(&args).live);
            assert_eq!(
                recorded_element::<Payload>(42, &args, false, |_, _, _| panic!("no geometry")),
                Some((7, None))
            );
            assert_eq!(
                recorded_element::<Payload>(42, &args, true, |_, i, value| Some((
                    i as f64,
                    value as f64
                ))),
                Some((7, Some((1.0, 5.0))))
            );
            store.publish(42, 7, Payload(vec![6, 7]));
            assert_eq!(window(42, &handle), None);
            assert!(!owner(&args).live);
            assert!(store.target_pid(&args).is_err());
            assert_eq!(
                recorded_element::<Payload>(42, &args, true, |_, _, _| panic!("retired")),
                None
            );
        });
    }

    #[test]
    fn publish_then_resolve_returns_projection() {
        let cache = SnapshotStore::new();
        let id = cache.publish(42, 7, Payload(vec![10, 20, 30]));
        let result = cache
            .resolve(
                42,
                &serde_json::json!({ "element_token": token_for(id, 2) }),
            )
            .unwrap();
        assert!(matches!(
            result,
            ResolvedElement::Element { element: 30, .. }
        ));
    }

    #[test]
    fn stale_token_for_a_process_with_no_snapshot_says_snapshots_are_per_session() {
        let cache = SnapshotStore::<Payload>::new();
        let error = cache
            .resolve(7, &serde_json::json!({ "element_token": token_for(0, 0) }))
            .unwrap_err();
        let structured = error.structured_content.unwrap();
        assert_eq!(structured["refusal"]["code"], "stale_element_token");
        let message = structured["refusal"]["message"].as_str().unwrap();
        assert!(
            message.contains("pid 7 has no current snapshot"),
            "{message}"
        );
        assert!(message.contains("\"session\" label"), "{message}");
    }

    #[test]
    fn token_resolution_rejects_conflicting_windows() {
        let cache = SnapshotStore::new();
        let token = token_for(cache.publish(7, 42, Payload(vec![1])), 0);
        let mut args = serde_json::json!({ "element_token": token });
        for window_id in [None, Some(42)] {
            if let Some(window_id) = window_id {
                args["window_id"] = serde_json::json!(window_id);
            }
            assert!(matches!(
                cache.resolve(7, &args).unwrap(),
                ResolvedElement::Element { window_id: 42, .. }
            ));
        }
        args["window_id"] = serde_json::json!(99);
        let error = cache.resolve(7, &args).unwrap_err();
        let refusal = &error.structured_content.unwrap()["refusal"];
        assert_eq!(refusal["code"], "conflicting_element_target");
        let message = refusal["message"].as_str().unwrap();
        assert!(message.contains("window_id 42"), "{message}");
        assert!(
            message.contains("get_window_state with window_id 99"),
            "{message}"
        );
    }

    #[test]
    fn token_of_an_owner_window_addresses_its_owned_dialog() {
        let cache = SnapshotStore::new();
        // 42 is the main window; 99 is its dialog, 100 a dialog of that dialog,
        // 7 an unrelated window.
        let token = token_for(cache.publish(7, 42, Payload(vec![1, 2])), 1);
        cache.set_window_owner_resolver(Arc::new(|window| match window {
            99 => Some(42),
            100 => Some(99),
            _ => None,
        }));
        for dialog in [99, 100] {
            let args = serde_json::json!({ "element_token": token, "window_id": dialog });
            // The owner stays the delivery window.
            assert!(matches!(
                cache.resolve(7, &args).unwrap(),
                ResolvedElement::Element {
                    window_id: 42,
                    element_index: 1,
                    ..
                }
            ));
        }
        let unrelated = serde_json::json!({ "element_token": token, "window_id": 7 });
        assert_eq!(
            cache
                .resolve(7, &unrelated)
                .unwrap_err()
                .structured_content
                .unwrap()["refusal"]["code"],
            "conflicting_element_target"
        );
    }

    /// The IR-04 call sequence on Windows: the owner window is read (its UIA
    /// tree nests the cookie dialog), list_windows then shows the dialog as its
    /// own window, and the agent clicks the dialog's button with the dialog's
    /// window_id. Without an owner resolver (the old behaviour) every attempt
    /// is refused; with one, every attempt resolves.
    #[test]
    fn ir04_owned_dialog_click_sequence_repeats() {
        const MAIN: u64 = 66158;
        const DIALOG: u64 = 196632;
        let (mut before_refused, mut after_resolved) = (0, 0);
        for _ in 0..20 {
            for with_owner in [false, true] {
                let cache = SnapshotStore::new();
                if with_owner {
                    cache.set_window_owner_resolver(Arc::new(|w| (w == DIALOG).then_some(MAIN)));
                }
                let token = token_for(cache.publish(8132, MAIN, Payload(vec![1, 2])), 0);
                let args = serde_json::json!({
                    "pid": 8132, "window_id": DIALOG, "element_token": token
                });
                match cache.resolve(8132, &args) {
                    Err(error) => {
                        assert_eq!(
                            error.structured_content.unwrap()["refusal"]["code"],
                            "conflicting_element_target"
                        );
                        before_refused += 1;
                    }
                    Ok(ResolvedElement::Element {
                        window_id: MAIN, ..
                    }) => after_resolved += 1,
                    Ok(_) => panic!("unexpected resolution"),
                }
            }
        }
        assert_eq!((before_refused, after_resolved), (20, 20));
    }

    #[test]
    fn owner_cycles_terminate_and_are_refused() {
        let cache = SnapshotStore::new();
        let token = token_for(cache.publish(7, 42, Payload(vec![1])), 0);
        cache.set_window_owner_resolver(Arc::new(|window| match window {
            1 => Some(2),
            2 => Some(1),
            _ => None,
        }));
        let args = serde_json::json!({ "element_token": token, "window_id": 1 });
        assert_eq!(
            cache
                .resolve(7, &args)
                .unwrap_err()
                .structured_content
                .unwrap()["refusal"]["code"],
            "conflicting_element_target"
        );
    }

    #[test]
    fn membership_matches_payload_length() {
        let cache = SnapshotStore::new();
        let id = cache.publish(9, 99, Payload(vec![1, 2, 3, 4, 5]));
        for index in 0..5 {
            assert!(cache
                .resolve(
                    9,
                    &serde_json::json!({ "element_token": token_for(id, index) })
                )
                .is_ok());
        }
        assert!(cache
            .resolve(9, &serde_json::json!({ "element_token": token_for(id, 5) }))
            .is_err());
    }

    #[test]
    fn semantic_membership_ignores_capture_only_publication() {
        let cache = SnapshotStore::new();
        assert!(!cache.contains_window(9, 99));
        assert!(!cache.contains_semantic_window(9, 99));

        cache
            .publish_capture_for_session(9, 99, Payload(vec![]), None, Some(1.0))
            .unwrap();
        assert!(cache.contains_window(9, 99));
        assert!(!cache.contains_semantic_window(9, 99));

        cache.publish(9, 99, Payload(vec![]));
        assert!(cache.contains_semantic_window(9, 99));
        assert!(!cache.contains_semantic_window(9, 100));
        assert!(!cache.contains_semantic_window(10, 99));

        cache.remove(9, 99, None);
        assert!(!cache.contains_window(9, 99));
        assert!(!cache.contains_semantic_window(9, 99));
    }

    fn token_refusal(cache: &SnapshotStore<Payload>, pid: i32, token: &str) -> serde_json::Value {
        cache
            .resolve(pid, &serde_json::json!({ "element_token": token }))
            .unwrap_err()
            .structured_content
            .unwrap()
    }

    #[test]
    fn malformed_token_is_invalid_not_stale() {
        let cache = SnapshotStore::new();
        cache.publish(10, 1, Payload(vec![0]));
        assert_eq!(
            token_refusal(&cache, 10, "garbage")["refusal"]["code"],
            "invalid_element_token"
        );
    }

    /// #9346: a row sent as the JSON number `39` (or any non-string) was read
    /// as "no token", so `type_text` typed wherever focus was and reported
    /// success. It is refused; only an absent or null token means "none".
    #[test]
    fn non_string_token_is_invalid_not_ignored() {
        let cache = SnapshotStore::new();
        let id = cache.publish(10, 1, Payload(vec![0, 1]));
        for value in [
            serde_json::json!(1),
            serde_json::json!({ "element_token": token_for(id, 1) }),
            serde_json::json!([token_for(id, 1)]),
            serde_json::json!(true),
        ] {
            let refusal = cache
                .resolve(10, &serde_json::json!({ "element_token": value }))
                .unwrap_err()
                .structured_content
                .unwrap();
            assert_eq!(
                refusal["refusal"]["code"], "invalid_element_token",
                "{value}"
            );
            let message = refusal["refusal"]["message"].as_str().unwrap();
            assert!(message.contains("must be a string"), "{message}");
            assert!(message.contains(&token_for(id, 11)), "{message}");
        }
        for absent in [
            serde_json::json!({}),
            serde_json::json!({ "element_token": null }),
        ] {
            assert!(matches!(
                cache.resolve(10, &absent),
                Ok(ResolvedElement::None)
            ));
        }
    }

    #[test]
    fn tokens_in_different_pids_dont_collide() {
        let cache = SnapshotStore::new();
        let first = cache.publish(100, 11, Payload(vec![0]));
        cache.publish(200, 22, Payload(vec![0]));
        assert_eq!(
            token_refusal(&cache, 200, &token_for(first, 0))["refusal"]["code"],
            "stale_element_token"
        );
    }

    /// R4. A refusal is supposed to tell the caller what *is* current so it can
    /// recover without a blind re-read. The token-only path (a call carrying
    /// `element_token` and no `pid`, which `fill_pid_from_token` resolves before
    /// dispatch) used to answer only "stale or unknown", naming nothing.
    ///
    /// This is the TLA+ finding replayed against the real store: read, read,
    /// act with the token from the first read and no pid.
    #[test]
    fn the_token_only_refusal_names_the_current_snapshots() {
        let cache = SnapshotStore::new();
        let first = cache.publish(10, 100, Payload(vec![1, 2, 3]));
        let current = cache.publish(10, 100, Payload(vec![4, 5, 6])).to_owned();
        assert_ne!(first, current);

        let mut token_only = serde_json::json!({ "element_token": token_for(first, 0) });
        let refusal = crate::element_token::fill_pid_from_token(&mut token_only, |args| {
            cache.token_owner(args)
        })
        .expect_err("a token whose snapshot is gone must be refused");

        let structured = refusal.structured_content.clone().unwrap();
        assert_eq!(structured["refusal"]["code"], "stale_element_token");
        // The pid the token belonged to, and what is current for it.
        assert_eq!(structured["pid"], 10);
        assert_eq!(
            structured["current_snapshots"],
            serde_json::json!([{
                "snapshot_id": format_snapshot_id(current),
                "window_id": 100,
            }])
        );

        let text = crate::snapshot_test_support::text(&refusal);
        assert!(
            text.contains(&format_snapshot_id(current)),
            "the message must name the current snapshot: {text}"
        );
        assert!(text.contains("current snapshots for pid 10"), "{text}");

        // Both refusal shapes now report the same field.
        let with_pid = token_refusal(&cache, 10, &token_for(first, 0));
        assert_eq!(
            structured["current_snapshots"], with_pid["current_snapshots"],
            "the token-only refusal reports what the pid-carrying refusal reports"
        );
    }

    /// A token this runtime never minted cannot be attributed, and the refusal
    /// says that rather than inventing a snapshot.
    #[test]
    fn an_unattributable_token_is_refused_without_inventing_a_snapshot() {
        let cache = SnapshotStore::new();
        cache.publish(10, 100, Payload(vec![1, 2, 3]));

        let mut unknown = serde_json::json!({ "element_token": token_for(0xdead_beef, 0) });
        let refusal =
            crate::element_token::fill_pid_from_token(&mut unknown, |args| cache.token_owner(args))
                .expect_err("an unknown token is refused");
        let structured = refusal.structured_content.clone().unwrap();
        assert_eq!(structured["refusal"]["code"], "stale_element_token");
        assert!(
            structured.get("current_snapshots").is_none(),
            "no attribution, no snapshot claim: {structured}"
        );
        let text = crate::snapshot_test_support::text(&refusal);
        assert!(text.contains("cannot be attributed to a pid"), "{text}");
        assert!(
            !text.contains(&format_snapshot_id(1)) && !text.contains("window 100"),
            "an unattributed refusal must not name another process's snapshot: {text}"
        );
    }

    /// Attribution survives retirement, so a token one read behind still says
    /// whose snapshots replaced it — but a token retired by `clear` is gone.
    #[test]
    fn a_retired_snapshot_still_attributes_its_token() {
        let cache = SnapshotStore::new();
        let first = cache.publish(7, 42, Payload(vec![1]));
        cache.remove(7, 42, None);
        let owner = cache.token_owner(&serde_json::json!({ "element_token": token_for(first, 0) }));
        assert_eq!(owner.pid, Some(7));
        assert!(owner.current.is_empty(), "the lane was removed");
        assert!(!owner.live, "a removed snapshot is not live");

        let mut args = serde_json::json!({ "element_token": token_for(first, 0) });
        let refusal =
            crate::element_token::fill_pid_from_token(&mut args, |args| cache.token_owner(args))
                .expect_err("the snapshot is gone");
        let text = crate::snapshot_test_support::text(&refusal);
        assert!(
            text.contains("pid 7 has no current snapshot"),
            "a known pid with nothing current says so: {text}"
        );
        assert!(text.contains(SESSION_SCOPED_SNAPSHOTS), "{text}");
        assert_eq!(
            refusal.structured_content.unwrap()["current_snapshots"],
            serde_json::json!([])
        );
    }

    #[test]
    fn stale_token_names_the_current_snapshots() {
        let cache = SnapshotStore::new();
        let current = cache.publish(1, 555, Payload(vec![0]));
        let structured = token_refusal(&cache, 1, &token_for(0xdead, 0));
        assert_eq!(structured["refusal"]["code"], "stale_element_token");
        assert_eq!(
            structured["current_snapshots"],
            serde_json::json!([{ "snapshot_id": format_snapshot_id(current), "window_id": 555 }])
        );
        let message = structured["refusal"]["message"].as_str().unwrap();
        assert!(message.contains("current snapshots for pid 1"), "{message}");
        assert!(
            !message.contains(SESSION_SCOPED_SNAPSHOTS),
            "a caller with snapshots needs no session hint: {message}"
        );
    }

    #[test]
    fn clear_then_publish_starts_clean() {
        let cache = SnapshotStore::new();
        let first = cache.publish(1, 1, Payload(vec![0]));
        assert_eq!(cache.clear(), 1);
        assert_eq!(cache.clear(), 0);
        assert_eq!(
            token_refusal(&cache, 1, &token_for(first, 0))["refusal"]["code"],
            "stale_element_token"
        );
        let second = cache.publish(1, 1, Payload(vec![0]));
        assert!(cache
            .resolve(
                1,
                &serde_json::json!({ "element_token": token_for(second, 0) })
            )
            .is_ok());
    }

    #[test]
    fn missing_token_resolves_to_none() {
        assert!(matches!(
            SnapshotStore::<Payload>::new()
                .resolve(1, &serde_json::json!({}))
                .unwrap(),
            ResolvedElement::None
        ));
    }

    #[test]
    fn runtime_store_discovery_is_weak_and_shared_across_calls() {
        crate::tool::with_runtime_scope("token-discovery-test".into(), || {
            let cache = Arc::new(SnapshotStore::<Payload>::new());
            register_runtime_store(&cache);
            assert!(Arc::ptr_eq(
                &cache,
                &current_runtime_store::<Payload>().unwrap()
            ));
            drop(cache);
            assert!(current_runtime_store::<Payload>().is_none());
        });
    }

    fn refusal_code(result: ToolResult) -> String {
        result.structured_content.unwrap()["code"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    fn scale(cache: &SnapshotStore<Payload>, window_id: u64, session: &str) -> Option<f64> {
        cache
            .screenshot_context(10, Some(window_id), Some(session))
            .ok()
            .map(|context| context.scale)
    }

    fn current_frame(cache: &SnapshotStore<Payload>, session: &str) -> ScreenshotContext {
        cache
            .screenshot_context(10, Some(20), Some(session))
            .unwrap()
    }

    #[test]
    fn screenshot_coordinates_never_borrow_another_sessions_latest_transform() {
        let cache = SnapshotStore::new();
        cache.publish_for_session(10, 20, Payload(vec![]), Some("client-a"), Some(7.35));
        assert_eq!(scale(&cache, 20, "client-a"), Some(7.35));

        cache.publish_for_session(10, 20, Payload(vec![]), Some("client-b"), Some(1.0));
        assert_eq!(scale(&cache, 20, "client-b"), Some(1.0));
        assert_eq!(
            scale(&cache, 20, "client-a"),
            Some(7.35),
            "a keeps the frame of its own screenshot"
        );
        let refusal = cache
            .screenshot_context(10, Some(20), Some("client-c"))
            .expect_err("a session without a screenshot of its own is refused");
        assert_eq!(refusal_code(refusal), "screenshot_context_missing");
    }

    #[test]
    fn window_pixels_need_a_session_screenshot_unless_marked_native() {
        let cache = SnapshotStore::new();
        let session = |extra: serde_json::Value| {
            let mut args = serde_json::json!({ "_session_id": "client-a" });
            args.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            args
        };
        let refusal = cache
            .screenshot_scale(10, Some(20), &session(serde_json::json!({})))
            .expect_err("pixels without a read are refused");
        assert_eq!(refusal_code(refusal), "screenshot_context_missing");
        let native = session(serde_json::json!({ NATIVE_WINDOW_PIXELS_ARG: true }));
        assert_eq!(cache.screenshot_scale(10, Some(20), &native).unwrap(), 1.0);

        // Native pixels ignore the session's screenshot scale; other calls use it.
        cache.publish_for_session(10, 20, Payload(vec![]), Some("client-a"), Some(2.5));
        assert_eq!(cache.screenshot_scale(10, Some(20), &native).unwrap(), 1.0);
        assert_eq!(
            cache
                .screenshot_scale(10, Some(20), &session(serde_json::json!({})))
                .unwrap(),
            2.5
        );
        // Only the boolean true marks native pixels.
        let refusal = cache
            .screenshot_scale(
                10,
                Some(21),
                &session(serde_json::json!({ NATIVE_WINDOW_PIXELS_ARG: "true" })),
            )
            .expect_err("a non-boolean marker is not native pixels");
        assert_eq!(refusal_code(refusal), "screenshot_context_missing");
    }

    #[test]
    fn screenshot_transforms_are_independent_across_windows() {
        let cache = SnapshotStore::new();
        cache.publish_for_session(10, 20, Payload(vec![]), Some("client-a"), Some(7.35));
        cache.publish_for_session(10, 21, Payload(vec![]), Some("client-b"), Some(2.0));
        assert_eq!(scale(&cache, 20, "client-a"), Some(7.35));
        assert_eq!(scale(&cache, 21, "client-b"), Some(2.0));
    }

    #[test]
    fn same_session_latest_snapshot_replaces_or_refuses_older_image_context() {
        let cache = SnapshotStore::new();
        cache.publish_for_session(10, 20, Payload(vec![]), Some("client-a"), Some(7.35));
        cache.publish_for_session(10, 20, Payload(vec![]), Some("client-a"), Some(1.0));
        assert_eq!(
            scale(&cache, 20, "client-a"),
            Some(1.0),
            "a newer native capture replaces the older resized frame"
        );

        cache.publish_for_session(10, 20, Payload(vec![]), Some("client-a"), None);
        assert_eq!(
            scale(&cache, 20, "client-a"),
            None,
            "a newer tree-only observation retires the older image frame"
        );
    }

    #[test]
    fn tree_only_read_keeps_the_screenshot_frame_while_the_window_keeps_its_size() {
        let cache = SnapshotStore::new();
        let size = Some((900.0, 680.0));
        cache.publish_sized_for_session(10, 20, Payload(vec![1]), Some("a"), Some(2.0), size);
        let image = current_frame(&cache, "a").frame_id;
        cache.publish_sized_for_session(10, 20, Payload(vec![1, 2]), Some("a"), None, size);
        assert_eq!(scale(&cache, 20, "a"), Some(2.0), "same size: frame kept");
        assert_eq!(current_frame(&cache, "a").frame_id, image, "same image");
        cache.publish_sized_for_session(10, 20, Payload(vec![1]), Some("a"), None, size);
        assert_eq!(
            scale(&cache, 20, "a"),
            Some(2.0),
            "kept across repeated tree reads"
        );

        cache.publish_sized_for_session(
            10,
            20,
            Payload(vec![1]),
            Some("a"),
            None,
            Some((901.0, 680.0)),
        );
        assert_eq!(scale(&cache, 20, "a"), None, "resized: frame retired");

        cache.publish_sized_for_session(10, 20, Payload(vec![1]), Some("a"), Some(1.0), size);
        cache.publish_sized_for_session(10, 20, Payload(vec![1]), Some("b"), None, size);
        assert_eq!(
            scale(&cache, 20, "a"),
            Some(1.0),
            "another session's tree read leaves a's frame"
        );
        assert_eq!(
            scale(&cache, 20, "b"),
            None,
            "never inherits a foreign frame"
        );

        cache.publish_sized_for_session(10, 20, Payload(vec![1]), Some("a"), Some(1.0), size);
        cache.publish_sized_for_session(10, 20, Payload(vec![1]), Some("a"), None, None);
        assert_eq!(scale(&cache, 20, "a"), None, "unknown size: frame retired");
    }

    #[test]
    fn screenshot_only_read_refreshes_the_frame_and_keeps_tokens() {
        let cache = SnapshotStore::new();
        let first = cache.record_read(
            10,
            20,
            Some("a"),
            None,
            SnapshotFrameInput::Captured {
                scale: 1.0,
                window_size: None,
            },
        );
        assert!(first.id.is_some());
        assert!(!first.refreshed);
        assert!(!cache.contains_semantic_window(10, 20));
        assert_eq!(scale(&cache, 20, "a"), Some(1.0));
        let (id, _) = cache
            .publish_sized_for_session(10, 20, Payload(vec![5, 6, 7]), Some("a"), None, None)
            .unwrap();
        assert_eq!(scale(&cache, 20, "a"), None);
        let update = cache.record_read(
            10,
            20,
            Some("a"),
            None,
            SnapshotFrameInput::Captured {
                scale: 2.0,
                window_size: Some((10.0, 10.0)),
            },
        );
        assert!(update.refreshed && update.invalidated.is_empty());
        assert_eq!(update.id, Some(id));
        assert_eq!(scale(&cache, 20, "a"), Some(2.0));
        let token = serde_json::json!({ "element_token": token_for(id, 2) });
        assert!(matches!(
            cache.resolve(10, &token).unwrap(),
            ResolvedElement::Element { element: 7, .. }
        ));

        // A capture-only snapshot has no rows to keep.
        let old = cache.record_read(
            10,
            21,
            Some("a"),
            None,
            SnapshotFrameInput::Captured {
                scale: 1.0,
                window_size: None,
            },
        );
        let new = cache.record_read(
            10,
            21,
            Some("a"),
            None,
            SnapshotFrameInput::Captured {
                scale: 2.0,
                window_size: None,
            },
        );
        assert!(!new.refreshed);
        assert_ne!(old.id, new.id);
        assert_eq!(new.invalidated, [old.id.unwrap()]);
        assert!(!cache.contains_semantic_window(10, 21));
    }

    #[test]
    fn snapshot_frame_input_distinguishes_failed_resized_and_omitted_reads() {
        let cache = SnapshotStore::new();
        let size = (900.0, 680.0);

        // (a) Failed on a never-captured window reports capture_failed with error details
        // and never blames a window resize.
        cache.record_read(
            10,
            30,
            Some("a"),
            Some(Payload(vec![1])),
            SnapshotFrameInput::Failed {
                code: "px_capture_unavailable".into(),
                timed_out: true,
            },
        );
        let refused = cache
            .screenshot_context(10, Some(30), Some("a"))
            .unwrap_err();
        let structured = refused.structured_content.clone().unwrap();
        let text = crate::snapshot_test_support::text(&refused);
        assert_eq!(structured["code"], "screenshot_context_missing");
        assert_eq!(structured["effect"], "refused");
        assert_eq!(structured["reason"], "capture_failed");
        assert_eq!(structured["capture_error_code"], "px_capture_unavailable");
        assert_eq!(structured["capture_timed_out"], true);
        assert!(structured.get("hint").is_none());
        assert!(!text.contains("changed size"), "{text}");
        assert!(text.contains("timed out"), "{text}");
        assert!(text.contains("capture_timeout_ms"), "{text}");
        assert!(text.contains("screenshot_frame_valid"), "{text}");

        // Window-less lookup with one failed snapshot surfaces capture_failed too.
        let windowless = cache.screenshot_context(10, None, Some("a")).unwrap_err();
        assert_eq!(
            windowless.structured_content.unwrap()["reason"],
            "capture_failed"
        );

        // Non-timeout failure omits timeout guidance and sets capture_timed_out: false.
        cache.record_read(
            10,
            31,
            Some("a"),
            Some(Payload(vec![1])),
            SnapshotFrameInput::Failed {
                code: "px_frame_mismatch".into(),
                timed_out: false,
            },
        );
        let refused = cache
            .screenshot_context(10, Some(31), Some("a"))
            .unwrap_err();
        let structured = refused.structured_content.clone().unwrap();
        let text = crate::snapshot_test_support::text(&refused);
        assert_eq!(structured["reason"], "capture_failed");
        assert_eq!(structured["capture_error_code"], "px_frame_mismatch");
        assert_eq!(structured["capture_timed_out"], false);
        assert!(!text.contains("changed size"), "{text}");
        assert!(!text.contains("capture_timeout_ms"), "{text}");
        assert!(text.contains("px_frame_mismatch"), "{text}");

        // Window-less lookup with multiple snapshots stays ambiguous.
        let ambiguous = cache.screenshot_context(10, None, Some("a")).unwrap_err();
        assert_eq!(
            ambiguous.structured_content.unwrap()["reason"],
            "ambiguous_window"
        );

        // (b) Failed on an already-captured window retires the stale frame even at the
        // same logical size, and leaves other sessions untouched.
        cache.record_read(
            10,
            32,
            Some("a"),
            Some(Payload(vec![1])),
            SnapshotFrameInput::Captured {
                scale: 2.0,
                window_size: Some(size),
            },
        );
        cache.record_read(
            10,
            32,
            Some("b"),
            Some(Payload(vec![1])),
            SnapshotFrameInput::Captured {
                scale: 2.0,
                window_size: Some(size),
            },
        );
        assert_eq!(scale(&cache, 32, "a"), Some(2.0));
        cache.record_read(
            10,
            32,
            Some("a"),
            Some(Payload(vec![1, 2])),
            SnapshotFrameInput::Failed {
                code: "px_capture_unavailable".into(),
                timed_out: true,
            },
        );
        let refused = cache
            .screenshot_context(10, Some(32), Some("a"))
            .unwrap_err();
        assert_eq!(
            refused.structured_content.unwrap()["reason"],
            "capture_failed"
        );
        assert_eq!(
            scale(&cache, 32, "b"),
            Some(2.0),
            "another session's frame stays intact"
        );

        // Screenshot-only failure retires the prior frame while keeping semantic tokens valid.
        let captured = cache.record_read(
            10,
            33,
            Some("a"),
            Some(Payload(vec![42])),
            SnapshotFrameInput::Captured {
                scale: 1.0,
                window_size: Some(size),
            },
        );
        let sid = captured.id.unwrap();
        let update = cache.record_read(
            10,
            33,
            Some("a"),
            None,
            SnapshotFrameInput::Failed {
                code: "px_capture_unavailable".into(),
                timed_out: false,
            },
        );
        assert!(update.id.is_none() && !update.refreshed && update.invalidated.is_empty());
        assert!(matches!(
            cache
                .resolve(
                    10,
                    &serde_json::json!({ "element_token": token_for(sid, 0), "_session_id": "a" }),
                )
                .unwrap(),
            ResolvedElement::Element { element: 42, .. }
        ));
        let refused = cache
            .screenshot_context(10, Some(33), Some("a"))
            .unwrap_err();
        assert_eq!(
            refused.structured_content.unwrap()["reason"],
            "capture_failed"
        );

        // (c) Omitted at same size keeps frame; different size -> window_resized;
        // unknown size or no prior frame -> no_screenshot without resize blame.
        cache.record_read(
            10,
            34,
            Some("a"),
            Some(Payload(vec![1])),
            SnapshotFrameInput::Captured {
                scale: 2.0,
                window_size: Some(size),
            },
        );
        let prior_frame = cache.screenshot_context(10, Some(34), Some("a")).unwrap();
        cache.record_read(
            10,
            34,
            Some("a"),
            Some(Payload(vec![1, 2])),
            SnapshotFrameInput::Omitted {
                window_size: Some((900.4, 679.6)),
            },
        );
        assert_eq!(
            cache
                .screenshot_context(10, Some(34), Some("a"))
                .unwrap()
                .frame_id,
            prior_frame.frame_id,
            "same size within 0.5 pt preserves prior frame"
        );

        cache.record_read(
            10,
            34,
            Some("a"),
            Some(Payload(vec![1, 2])),
            SnapshotFrameInput::Omitted {
                window_size: Some((901.0, 680.0)),
            },
        );
        let resized = cache
            .screenshot_context(10, Some(34), Some("a"))
            .unwrap_err();
        let resized_text = crate::snapshot_test_support::text(&resized);
        assert_eq!(
            resized.structured_content.unwrap()["reason"],
            "window_resized"
        );
        assert!(resized_text.contains("changed size"), "{resized_text}");

        // Unknown size after a captured frame retires it as no_screenshot, not window_resized.
        cache.record_read(
            10,
            34,
            Some("a"),
            Some(Payload(vec![1])),
            SnapshotFrameInput::Captured {
                scale: 2.0,
                window_size: Some(size),
            },
        );
        cache.record_read(
            10,
            34,
            Some("a"),
            Some(Payload(vec![1])),
            SnapshotFrameInput::Omitted { window_size: None },
        );
        let unknown = cache
            .screenshot_context(10, Some(34), Some("a"))
            .unwrap_err();
        let unknown_text = crate::snapshot_test_support::text(&unknown);
        assert_eq!(
            unknown.structured_content.unwrap()["reason"],
            "no_screenshot"
        );
        assert!(!unknown_text.contains("changed size"), "{unknown_text}");

        // Omitted on a never-captured window reports no_screenshot without resize blame.
        cache.record_read(
            10,
            35,
            Some("a"),
            Some(Payload(vec![1])),
            SnapshotFrameInput::Omitted {
                window_size: Some(size),
            },
        );
        let never = cache
            .screenshot_context(10, Some(35), Some("a"))
            .unwrap_err();
        let never_text = crate::snapshot_test_support::text(&never);
        assert_eq!(never.structured_content.unwrap()["reason"], "no_screenshot");
        assert!(!never_text.contains("changed size"), "{never_text}");
    }

    #[test]
    fn missing_frame_refusals_say_why() {
        let cache = SnapshotStore::new();
        let reason = |cache: &SnapshotStore<Payload>, window: u64| {
            let refused = cache
                .screenshot_context(10, Some(window), Some("a"))
                .unwrap_err();
            let structured = refused.structured_content.clone().unwrap();
            assert_eq!(structured["code"], "screenshot_context_missing");
            let reason = structured["reason"].as_str().unwrap().to_owned();
            // Only the misses a session label can explain point at it.
            let session_explained =
                matches!(reason.as_str(), "window_never_read" | "other_session");
            assert_eq!(
                structured.get("hint").and_then(|hint| hint.as_str()),
                session_explained.then_some(SESSION_SCOPED_SNAPSHOTS),
                "{reason}"
            );
            (reason, crate::snapshot_test_support::text(&refused))
        };
        let (why, text) = reason(&cache, 20);
        assert_eq!(why, "window_never_read");
        assert!(
            text.contains("get_window_state(pid:10, window_id:20)"),
            "{text}"
        );
        assert!(text.contains("another window's"), "{text}");

        cache.publish_for_session(10, 20, Payload(vec![1]), Some("a"), None);
        assert_eq!(reason(&cache, 20).0, "no_screenshot");

        cache.publish_for_session(10, 21, Payload(vec![1]), Some("b"), Some(1.0));
        assert_eq!(reason(&cache, 21).0, "other_session");
    }

    #[test]
    fn bare_row_number_resolves_against_the_named_windows_current_snapshot() {
        let cache = SnapshotStore::new();
        let first = cache.publish(10, 20, Payload(vec![100, 101, 102]));
        cache.publish(10, 21, Payload(vec![200, 201]));

        let row = serde_json::json!({ "element_token": "2", "window_id": 20 });
        assert!(matches!(
            cache.resolve(10, &row).unwrap(),
            ResolvedElement::Element {
                window_id: 20,
                element_index: 2,
                element: 102
            }
        ));

        // Two windows and no window_id: refused, naming the full tokens.
        let refused = cache
            .resolve(10, &serde_json::json!({ "element_token": "1" }))
            .unwrap_err();
        let text = crate::snapshot_test_support::text(&refused);
        assert!(text.contains("is a row number, not a token"), "{text}");
        assert!(
            text.contains(&format!("\"{}\" (window 20)", token_for(first, 1))),
            "{text}"
        );

        // One snapshot for the pid: the row is unambiguous.
        let only = SnapshotStore::new();
        only.publish(11, 30, Payload(vec![7, 8]));
        assert!(matches!(
            only.resolve(11, &serde_json::json!({ "element_token": "1" }))
                .unwrap(),
            ResolvedElement::Element { element: 8, .. }
        ));

        // Garbage still fails, with the expected shape spelled out.
        let refused = cache
            .resolve(10, &serde_json::json!({ "element_token": "row11" }))
            .unwrap_err();
        let text = crate::snapshot_test_support::text(&refused);
        assert!(text.contains("use <snapshot_id>:<row>"), "{text}");
    }

    /// R3. A bare row number carries no snapshot id, so it names a read only
    /// while it is still the only read of that window the caller made. Acting
    /// with a row remembered from an earlier read must not silently act on
    /// whatever element now sits at that row.
    ///
    /// This is the TLA+ finding replayed against the real store: read (row [1]
    /// = 20), read again (row [1] = 88), act "1". Before the fix that acted on
    /// 88 and reported success.
    #[test]
    fn a_bare_row_number_does_not_re_point_at_a_newer_snapshot() {
        let cache = SnapshotStore::new();
        let first = cache.publish(10, 100, Payload(vec![10, 20, 30]));
        // The row the model read, and the element it saw there.
        let seen = match cache
            .resolve(
                10,
                &serde_json::json!({ "element_token": token_for(first, 1) }),
            )
            .unwrap()
        {
            ResolvedElement::Element { element, .. } => element,
            ResolvedElement::None => panic!("row [1] exists"),
        };
        assert_eq!(seen, 20);

        let second = cache.publish(10, 100, Payload(vec![99, 88, 77]));
        assert_ne!(first, second);
        let bare = serde_json::json!({ "pid": 10, "window_id": 100, "element_token": "1" });
        let refused = cache
            .resolve(10, &bare)
            .expect_err("a bare row from a retired read must be refused, not re-pointed");
        let text = crate::snapshot_test_support::text(&refused);
        assert!(
            text.contains("no longer names the read it was printed in"),
            "the refusal must say the row is stale: {text}"
        );
        assert!(
            text.contains(&token_for(second, 1)),
            "the refusal must name the current token for that row: {text}"
        );
        assert!(
            !text.contains("row [1] = ") && !text.contains("clicked"),
            "the refusal must not describe an action: {text}"
        );
        let structured = refused.structured_content.unwrap();
        assert_eq!(structured["refusal"]["code"], "invalid_element_token");
        assert_eq!(structured["reason"], "stale_bare_row");
        assert_eq!(structured["current_snapshot"], format_snapshot_id(second));
        assert_eq!(structured["window_id"], 100);

        // The full token from the read the caller meant still resolves — the
        // fix refuses the ambiguous form, it does not break element addressing.
        assert!(matches!(
            cache
                .resolve(
                    10,
                    &serde_json::json!({ "element_token": token_for(second, 1) })
                )
                .unwrap(),
            ResolvedElement::Element { element: 88, .. }
        ));
    }

    /// A bare row number names the caller's own read: another session reading
    /// the window does not re-point it, and the caller's own second read
    /// retires it.
    #[test]
    fn a_bare_row_number_follows_the_callers_own_reads() {
        let cache = SnapshotStore::new();
        cache
            .publish_for_session(10, 100, Payload(vec![1, 2]), Some("mine"), None)
            .unwrap();
        cache
            .publish_for_session(10, 100, Payload(vec![7, 8]), Some("theirs"), None)
            .unwrap();

        let row = |token: &str| {
            serde_json::json!({
                "window_id": 100,
                "element_token": token,
                "_session_id": "mine",
            })
        };
        assert!(
            matches!(
                cache.resolve(10, &row("0")).unwrap(),
                ResolvedElement::Element { element: 1, .. }
            ),
            "another session's read does not re-point my row"
        );

        // A caller's own second read spends the convenience too: the number
        // still cannot say which of its two reads printed it.
        cache
            .publish_for_session(10, 100, Payload(vec![5, 6]), Some("mine"), None)
            .unwrap();
        let refused = cache
            .resolve(10, &row("1"))
            .expect_err("two reads, one ambiguous number");
        assert_eq!(
            refused.structured_content.unwrap()["reason"],
            "stale_bare_row"
        );

        // A window this caller has read once is unambiguous.
        cache
            .publish_for_session(10, 101, Payload(vec![3, 4]), Some("mine"), None)
            .unwrap();
        assert!(matches!(
            cache
                .resolve(
                    10,
                    &serde_json::json!({
                        "window_id": 101,
                        "element_token": "1",
                        "_session_id": "mine",
                    }),
                )
                .unwrap(),
            ResolvedElement::Element { element: 4, .. }
        ));
    }

    /// #4722: two sessions reading the same window each keep their own latest
    /// snapshot. Another session's read, screenshot-only refresh, unscoped
    /// removal or reads of other windows never retire this session's tokens.
    #[test]
    fn another_sessions_read_of_the_same_window_keeps_this_sessions_tokens() {
        let cache = SnapshotStore::new();
        let as_session = |token: String, session: &str| serde_json::json!({ "element_token": token, "_session_id": session });
        let (mine, _) = cache
            .publish_for_session(10, 100, Payload(vec![1, 2, 3]), Some("a"), None)
            .unwrap();
        let (theirs, invalidated) = cache
            .publish_for_session(10, 100, Payload(vec![7, 8, 9]), Some("b"), Some(2.0))
            .unwrap();
        assert!(
            invalidated.is_empty(),
            "b's read must not retire a's snapshot: {invalidated:?}"
        );
        assert!(matches!(
            cache
                .resolve(10, &as_session(token_for(mine, 2), "a"))
                .unwrap(),
            ResolvedElement::Element {
                window_id: 100,
                element: 3,
                ..
            }
        ));
        assert!(matches!(
            cache
                .resolve(10, &as_session(token_for(theirs, 2), "b"))
                .unwrap(),
            ResolvedElement::Element { element: 9, .. }
        ));

        // a's bare row still names a's only read of the window.
        let row = serde_json::json!({ "element_token": "1", "window_id": 100, "_session_id": "a" });
        assert!(matches!(
            cache.resolve(10, &row).unwrap(),
            ResolvedElement::Element { element: 2, .. }
        ));

        // b's screenshot-only refresh updates b's frame, not a's snapshot.
        assert_eq!(
            cache
                .record_read(
                    10,
                    100,
                    Some("b"),
                    None,
                    SnapshotFrameInput::Captured {
                        scale: 3.0,
                        window_size: None,
                    },
                )
                .id,
            Some(theirs)
        );
        assert_eq!(scale(&cache, 100, "b"), Some(3.0));
        assert_eq!(scale(&cache, 100, "a"), None, "a never took a screenshot");

        // b reading more windows than the lane holds evicts only b's snapshots.
        for window_id in 101..=(100 + LRU_CAP_PER_PID as u64) {
            cache.publish_for_session(10, window_id, Payload(vec![0]), Some("b"), None);
        }
        // b's unscoped read of the window drops b's snapshot only.
        cache.publish_for_session(10, 100, Payload(vec![4]), Some("b"), None);
        assert!(cache.remove(10, 100, Some("b")).is_some());
        assert!(matches!(
            cache
                .resolve(10, &as_session(token_for(mine, 0), "a"))
                .unwrap(),
            ResolvedElement::Element { element: 1, .. }
        ));

        // a's own re-read still retires a's earlier snapshot.
        let (newer, invalidated) = cache
            .publish_for_session(10, 100, Payload(vec![5]), Some("a"), None)
            .unwrap();
        assert_eq!(invalidated, vec![mine]);
        let stale = cache
            .resolve(10, &as_session(token_for(mine, 0), "a"))
            .unwrap_err();
        assert_eq!(
            stale.structured_content.unwrap()["refusal"]["code"],
            "stale_element_token"
        );
        assert!(cache
            .resolve(10, &as_session(token_for(newer, 0), "a"))
            .is_ok());
    }

    /// A bare row number from a caller that has read nothing this session has
    /// no read behind it, and the refusal says so instead of guessing.
    #[test]
    fn a_bare_row_number_without_a_read_of_your_own_is_refused() {
        let cache = SnapshotStore::new();
        let current = cache
            .publish_for_session(10, 100, Payload(vec![1, 2]), Some("theirs"), None)
            .unwrap()
            .0;
        let refused = cache
            .resolve(
                10,
                &serde_json::json!({
                    "window_id": 100,
                    "element_token": "1",
                    "_session_id": "someone-else",
                }),
            )
            .expect_err("no read of mine, no row of mine");
        let text = crate::snapshot_test_support::text(&refused);
        assert!(text.contains("has not read"), "{text}");
        assert!(text.contains(&token_for(current, 1)), "{text}");
        assert_eq!(
            refused.structured_content.unwrap()["reason"],
            "unattributed_bare_row"
        );
    }

    /// The convenience still works where it is unambiguous: one read, still
    /// current, for the caller that made it.
    #[test]
    fn a_bare_row_number_resolves_after_the_callers_only_read() {
        let cache = SnapshotStore::new();
        cache.publish(10, 100, Payload(vec![10, 20, 30]));
        assert!(matches!(
            cache
                .resolve(
                    10,
                    &serde_json::json!({ "window_id": 100, "element_token": "1" }),
                )
                .unwrap(),
            ResolvedElement::Element { element: 20, .. }
        ));
    }

    #[test]
    fn out_of_range_row_explains_that_rows_belong_to_one_read() {
        let cache = SnapshotStore::new();
        let id = cache.publish(10, 20, Payload(vec![0; 44]));
        let refused = cache
            .resolve(
                10,
                &serde_json::json!({ "element_token": token_for(id, 48) }),
            )
            .unwrap_err();
        let text = crate::snapshot_test_support::text(&refused);
        assert!(
            text.contains("rows [0] to [43] only (44 element(s))"),
            "{text}"
        );
        assert!(text.contains("smaller max_elements"), "{text}");
        assert_eq!(
            refused.structured_content.unwrap()["refusal"]["code"],
            "invalid_element_token"
        );
    }

    #[test]
    fn window_relative_pixels_require_a_current_snapshot() {
        let cache = SnapshotStore::<Payload>::new();
        assert_eq!(scale(&cache, 20, "client-a"), None);
        cache.publish_for_session(10, 20, Payload(vec![]), Some("client-a"), Some(2.0));
        cache.remove(10, 20, Some("client-b"));
        assert_eq!(
            scale(&cache, 20, "client-a"),
            Some(2.0),
            "b removes only b's"
        );
        cache.remove(10, 20, Some("client-a"));
        assert_eq!(scale(&cache, 20, "client-a"), None);
    }

    #[test]
    fn window_less_screenshot_context_requires_one_agreed_transform() {
        let cache = SnapshotStore::new();
        assert!(cache
            .screenshot_context(10, None, Some("client-a"))
            .is_err());
        cache.publish_for_session(10, 20, Payload(vec![]), Some("client-a"), Some(2.0));
        cache.publish_for_session(10, 21, Payload(vec![]), Some("client-a"), Some(2.0));
        assert_eq!(
            cache
                .screenshot_context(10, None, Some("client-a"))
                .unwrap()
                .scale,
            2.0
        );
        cache.publish_for_session(10, 22, Payload(vec![]), Some("client-a"), Some(3.0));
        assert!(cache
            .screenshot_context(10, None, Some("client-a"))
            .is_err());
    }

    #[test]
    fn publication_reports_replaced_and_evicted_snapshots() {
        let cache = SnapshotStore::new();
        let (first, invalidated) = cache
            .publish_for_session(10, 0, Payload(vec![]), None, None)
            .unwrap();
        assert!(invalidated.is_empty());
        let (second, invalidated) = cache
            .publish_for_session(10, 0, Payload(vec![]), None, None)
            .unwrap();
        assert_eq!(invalidated, vec![first]);
        for window_id in 1..LRU_CAP_PER_PID as u64 {
            cache.publish(10, window_id, Payload(vec![]));
        }
        let (_, invalidated) = cache
            .publish_for_session(10, LRU_CAP_PER_PID as u64, Payload(vec![]), None, None)
            .unwrap();
        assert_eq!(invalidated, vec![second]);
    }

    #[test]
    fn session_retirement_removes_only_snapshots_owned_by_that_session() {
        let cache = SnapshotStore::new();
        cache.publish_for_session(10, 20, Payload(vec![]), Some("ending"), Some(7.35));
        cache.publish_for_session(10, 21, Payload(vec![]), Some("survivor"), Some(2.0));
        assert_eq!(cache.retire_session_screenshots("ending"), 1);
        assert_eq!(scale(&cache, 20, "ending"), None);
        assert_eq!(scale(&cache, 21, "survivor"), Some(2.0));
    }

    #[test]
    fn recreating_an_idle_reclaimed_implicit_session_keeps_its_old_tokens_stale() {
        use crate::session::{
            begin_session_dispatch, evict_idle_with_prefix, register_scoped_session_end_hook,
            SessionClientKind, SessionTransport,
        };
        let session = format!("snapshot-idle-implicit-{}", std::process::id());
        let cache = Arc::new(SnapshotStore::<Payload>::new());
        let retiring = cache.clone();
        let _hook = register_scoped_session_end_hook(move |ended| {
            retiring.retire_session_screenshots(ended);
        });
        let begin = || {
            begin_session_dispatch(
                &session,
                None,
                &session,
                true,
                SessionTransport::McpStdio,
                SessionClientKind::Mcp,
            )
        };
        let resolve =
            |token: &str| cache.resolve(10, &serde_json::json!({ "element_token": token }));

        let guard = begin().expect("first unnamed call starts the session");
        let (snapshot, _) = cache
            .publish_for_session(10, 20, Payload(vec![0, 1]), Some(&session), Some(1.0))
            .expect("live session publishes");
        let token = token_for(snapshot, 1);
        drop(guard);
        assert_eq!(
            evict_idle_with_prefix(std::time::Duration::ZERO, &session),
            std::slice::from_ref(&session)
        );

        let guard = begin().expect("next unnamed call recreates the session");
        assert!(resolve(&token).is_err());
        let (fresh, _) = cache
            .publish_for_session(10, 20, Payload(vec![0, 1]), Some(&session), Some(1.0))
            .expect("recreated session publishes again");
        assert!(matches!(
            resolve(&token_for(fresh, 1)).unwrap(),
            ResolvedElement::Element {
                window_id: 20,
                element: 1,
                ..
            }
        ));
        drop(guard);
        crate::session::end_session(&session);
        crate::session::revive_session(&session);
    }

    #[test]
    fn capture_completing_after_session_end_is_not_published() {
        let cache = SnapshotStore::new();
        let session = format!("snapshot-late-capture-{}", uuid::Uuid::new_v4());
        assert!(crate::session::fire_session_end(&session));
        assert_eq!(
            cache.publish_for_session(10, 20, Payload(vec![]), Some(&session), Some(7.35)),
            None
        );
        assert_eq!(scale(&cache, 20, &session), None);
    }

    struct DropCounter {
        owner: Weak<SnapshotStore<DropCounter>>,
        drops: Arc<AtomicUsize>,
    }
    impl SnapshotPayload for DropCounter {
        type Element = ();
        fn len(&self) -> usize {
            1
        }
        fn retain(&self, index: usize) -> Option<()> {
            (index == 0).then_some(())
        }
    }
    impl Drop for DropCounter {
        fn drop(&mut self) {
            if let Some(owner) = self.owner.upgrade() {
                assert!(
                    owner.inner.try_lock().is_ok(),
                    "native cleanup ran under the storage lock"
                );
            }
            self.drops.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn session_retirement_drops_payload_outside_lock() {
        let cache = Arc::new(SnapshotStore::new());
        let drops = Arc::new(AtomicUsize::new(0));
        cache.publish_for_session(
            10,
            20,
            DropCounter {
                owner: Arc::downgrade(&cache),
                drops: drops.clone(),
            },
            Some("ending"),
            Some(2.0),
        );
        assert_eq!(cache.retire_session_screenshots("ending"), 1);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        assert!(cache.inner.lock().unwrap().lanes.is_empty());
    }

    #[test]
    fn replacement_remove_and_clear_run_drop_outside_lock() {
        let cache = Arc::new(SnapshotStore::new());
        let drops = Arc::new(AtomicUsize::new(0));
        let payload = || DropCounter {
            owner: Arc::downgrade(&cache),
            drops: drops.clone(),
        };
        cache.publish(1, 1, payload());
        assert_eq!(drops.load(Ordering::SeqCst), 0);
        cache.publish(1, 1, payload());
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        cache.remove(1, 1, None);
        assert_eq!(drops.load(Ordering::SeqCst), 2);
        cache.publish(1, 1, payload());
        cache.clear();
        assert_eq!(drops.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn window_identity_preserves_high_bits_through_resolution_and_retirement() {
        let cache = SnapshotStore::new();
        let low = 7;
        let high = (1_u64 << 32) | low;
        let first = cache.publish(42, low, Payload(vec![10]));
        let second = cache.publish(42, high, Payload(vec![20]));
        let token = serde_json::json!({ "element_token": token_for(second, 0) });
        assert!(matches!(
            cache.resolve(42, &token).unwrap(),
            ResolvedElement::Element { window_id, element: 20, .. } if window_id == high
        ));
        cache.remove(42, high, None);
        assert!(cache.resolve(42, &token).is_err());
        assert!(matches!(
            cache
                .resolve(
                    42,
                    &serde_json::json!({ "element_token": token_for(first, 0) })
                )
                .unwrap(),
            ResolvedElement::Element { window_id: 7, .. }
        ));
    }

    #[test]
    fn bindings_sharing_a_scope_keep_independent_payload_ownership() {
        crate::tool::with_runtime_scope("snapshot-binding-ownership".into(), || {
            let first = Arc::new(SnapshotStore::new());
            let second = Arc::new(SnapshotStore::new());
            register_runtime_store(&first);
            register_runtime_store(&second);
            let first_id = first.publish(42, 7, Payload(vec![10]));
            let second_id = second.publish(42, 7, Payload(vec![20]));
            assert!(second
                .resolve(
                    42,
                    &serde_json::json!({ "element_token": token_for(first_id, 0) })
                )
                .is_err());
            drop(first);
            let resolved = second
                .resolve(
                    42,
                    &serde_json::json!({ "element_token": token_for(second_id, 0) }),
                )
                .unwrap();
            assert!(matches!(
                resolved,
                ResolvedElement::Element { element: 20, .. }
            ));
            assert!(Arc::ptr_eq(
                &current_runtime_store::<Payload>().unwrap(),
                &second
            ));
            retire_runtime_scope("snapshot-binding-ownership");
        });
    }

    #[test]
    fn recording_discovery_does_not_extend_payload_lifetime() {
        crate::tool::with_runtime_scope("snapshot-weak-discovery".into(), || {
            let cache = Arc::new(SnapshotStore::new());
            let drops = Arc::new(AtomicUsize::new(0));
            cache.publish(
                42,
                7,
                DropCounter {
                    owner: Arc::downgrade(&cache),
                    drops: drops.clone(),
                },
            );
            register_runtime_store(&cache);
            assert_eq!(Arc::strong_count(&cache), 1);
            drop(cache);
            assert_eq!(drops.load(Ordering::SeqCst), 1);
            assert!(current_runtime_store::<DropCounter>().is_none());
            {
                let caches = runtime_stores().lock().unwrap();
                assert!(!caches.contains_key("snapshot-weak-discovery"));
                if caches.is_empty() {
                    assert_eq!(caches.capacity(), 0);
                }
            }
            assert_eq!(retire_runtime_scope("snapshot-weak-discovery"), 0);
        });
    }
}
