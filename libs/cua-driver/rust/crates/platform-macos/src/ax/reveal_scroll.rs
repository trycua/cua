// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Background scroll through accessibility, for surfaces that drop
//! background wheel events and keystrokes (Electron/Chromium on macOS).
//!
//! There is no AX "scroll by N pixels" for web content, but every element
//! supports `AXScrollToVisible`, which scrolls its container just enough to
//! show it. Scrolling down by a distance is therefore: find the scroll
//! container under the point, find the element whose bottom edge lies about
//! that distance below the visible area, and reveal it. Up, left and right
//! mirror this. No event is posted and nothing is fronted.

use std::time::{Duration, Instant};

use core_foundation::base::{CFRelease, CFType, CFTypeRef, TCFType};

use super::bindings::{
    ax_get_window_id, copy_children, copy_element_attr, copy_string_attr, element_screen_frame,
    element_screen_rect, kAXErrorAPIDisabled, kAXErrorActionUnsupported, kAXErrorCannotComplete,
    kAXErrorInvalidUIElement, kAXErrorNotImplemented, kAXErrorSuccess, perform_action, AXError,
    AXUIElementCopyElementAtPosition, AXUIElementCreateApplication, AXUIElementRef,
    AXUIElementSetMessagingTimeout,
};

/// Roles that scroll their content.
const CONTAINER_ROLES: &[&str] = &["AXScrollArea", "AXWebArea"];
/// Chrome/separator roles that must not be treated as scrollable overflowing
/// content when checking whether a plain group clips past an edge.
const NON_CONTENT_SLIVER_ROLES: &[&str] = &[
    "AXSplitter",
    "AXScrollBar",
    "AXValueIndicator",
    "AXGrowArea",
];
/// Minimum number of distinct non-chrome clamped descendants required to
/// promote a non-scroll-role group solely on clamped slivers (so a single 1 pt
/// divider or 0 pt sentinel cannot shadow the real scroller).
const MIN_CLAMPED_DESCENDANTS: usize = 2;
/// Ancestors searched from the hit element for a scroll container.
const MAX_ASCENT: usize = 80;
/// Descendants visited when looking for the element to reveal.
const MAX_NODES: usize = 4_000;
/// Frames read across one scroll (candidate checks, all containers, and both
/// walk passes), with the scrolled-out rows passed over.
const MAX_FRAMES: usize = 40_000;
const MAX_DEPTH: usize = 80;
/// Maximum frames read while probing whether one ancestor clips content past
/// its edge in the scroll direction. Bounded so an already-at-end container
/// with thousands of children cannot exhaust the shared budget before outer
/// containers are checked.
const MAX_CLIPS_CHECKS: usize = 128;
/// Maximum siblings scanned at one level of `clips_past_edge_in` once at least
/// one child touching the target edge has already been queued for descent.
const MAX_CLIPS_SIBLINGS_WITH_TOUCHING: usize = 32;
/// Maximum descent depth when checking clipped edge-touching wrappers inside a
/// candidate container.
const MAX_CLIPS_DEPTH: usize = 16;
/// Extra target-edge clamped leaves kept beyond the worst-case `distance`
/// requirement so backup candidates remain available without walking thousands
/// of distant off-screen rows.
const CLAMPED_LEAF_BUFFER: usize = 64;
/// Maximum real-frame candidates queued past the viewport edge per container.
const MAX_BEYOND_ATTEMPTS: usize = 3;
/// Maximum clamped-sliver candidates queued past the viewport edge per container.
const MAX_CLAMPED_ATTEMPTS: usize = 4;
/// Maximum `AXScrollToVisible` actions actually dispatched per container when
/// earlier candidates produce no observed change.
const MAX_REVEAL_ATTEMPTS: usize = 4;
/// Poll schedule (ms) after the first `AXScrollToVisible` in a container.
/// Responsive renderers complete on the first tick; throttled background
/// Electron renderers or smooth-scroll animations get up to 550 ms before a
/// fallback reveal is dispatched.
const PRIMARY_REVEAL_POLL_DELAYS_MS: &[u64] = &[80, 120, 150, 200];
/// Shorter poll schedule (ms) for fallback candidates in the same container.
const FALLBACK_REVEAL_POLL_DELAYS_MS: &[u64] = &[100, 150];
/// Shared wall-clock budget for one [`reveal_scroll`] search across hit-test,
/// candidate discovery, all candidate containers, and both walk passes.
const SCROLL_BUDGET: Duration = Duration::from_secs(3);
/// Tight post-deadline grace cap granted to dispatch and verify the first
/// already-found candidate when the search finishes right at [`SCROLL_BUDGET`].
const REVEAL_GRACE_BUDGET: Duration = Duration::from_millis(350);
/// Minimum extent on both axes (pt) for a disjoint sibling to count as a
/// separate layout pane (e.g. a sidebar or adjacent column) rather than an
/// avatar, icon, or quote stripe.
const MIN_SIBLING_PANE_SPAN: f64 = 80.0;
/// Per-element AX messaging timeout, in seconds, matching other bounded AX
/// probes (`web_effect`, `fast_path_guard`, `security_prompt`) so a stalled
/// renderer cannot block an IPC for the system default (~6 s).
const AX_MESSAGING_TIMEOUT_SECONDS: f32 = 0.25;
/// Positive floor for `AXUIElementSetMessagingTimeout`: macOS treats `0.0` as
/// "reset to the system default (~6 s)".
const MIN_AX_MESSAGING_TIMEOUT_SECONDS: f32 = 0.01;

/// What a reveal scroll did.
#[derive(Debug, Clone, PartialEq)]
pub struct RevealOutcome {
    /// Role of the scroll container used.
    pub container_role: String,
    /// How far the content moved, in points, in the requested direction; `None` when the move was
    /// observed (or the revealed row left the tree) but its distance was not measured.
    pub moved: Option<f64>,
    /// False when the tree changed without confirming movement in the requested direction.
    pub confirmed: bool,
}

/// `[x, y, w, h]` in screen points.
type Rect = [f64; 4];

pub(crate) fn intersect(a: Rect, b: Rect) -> Option<Rect> {
    let left = a[0].max(b[0]);
    let top = a[1].max(b[1]);
    let right = (a[0] + a[2]).min(b[0] + b[2]);
    let bottom = (a[1] + a[3]).min(b[1] + b[3]);
    (right > left && bottom > top).then_some([left, top, right - left, bottom - top])
}

fn clip_to_window(frame: Rect, window: Option<Rect>) -> Option<Rect> {
    match window {
        Some(window) => intersect(frame, window),
        None => Some(frame),
    }
}

fn same_rect(a: Rect, b: Rect) -> bool {
    (a[0] - b[0]).abs() <= 1.0
        && (a[1] - b[1]).abs() <= 1.0
        && (a[2] - b[2]).abs() <= 1.0
        && (a[3] - b[3]).abs() <= 1.0
}

fn overlaps_cross_axis(rect: Rect, direction: &str, point: (f64, f64)) -> bool {
    if matches!(direction, "up" | "down") {
        rect[2] > 0.0 && point.0 >= rect[0] && point.0 <= rect[0] + rect[2]
    } else {
        rect[3] > 0.0 && point.1 >= rect[1] && point.1 <= rect[1] + rect[3]
    }
}

fn overlaps_main_axis(rect: Rect, direction: &str, point: (f64, f64)) -> bool {
    if matches!(direction, "up" | "down") {
        rect[3] > 0.0 && point.1 >= rect[1] && point.1 <= rect[1] + rect[3]
    } else {
        rect[2] > 0.0 && point.0 >= rect[0] && point.0 <= rect[0] + rect[2]
    }
}

fn cross_overlaps(a: Rect, b: Rect, direction: &str) -> bool {
    if matches!(direction, "up" | "down") {
        a[0] < b[0] + b[2] - 1.0 && b[0] < a[0] + a[2] - 1.0
    } else {
        a[1] < b[1] + b[3] - 1.0 && b[1] < a[1] + a[3] - 1.0
    }
}

fn main_span(rect: Rect, direction: &str) -> f64 {
    if matches!(direction, "up" | "down") {
        rect[3]
    } else {
        rect[2]
    }
}

fn cross_span(rect: Rect, direction: &str) -> f64 {
    if matches!(direction, "up" | "down") {
        rect[2]
    } else {
        rect[3]
    }
}

fn same_target_edge(a: Rect, b: Rect, direction: &str) -> bool {
    match direction {
        "down" => ((a[1] + a[3]) - (b[1] + b[3])).abs() <= 1.5,
        "up" => (a[1] - b[1]).abs() <= 1.5,
        "right" => ((a[0] + a[2]) - (b[0] + b[2])).abs() <= 1.5,
        "left" => (a[0] - b[0]).abs() <= 1.5,
        _ => false,
    }
}

fn contains_on_main_axis(outer: Rect, inner: Rect, direction: &str) -> bool {
    if matches!(direction, "up" | "down") {
        inner[1] >= outer[1] - 1.5 && inner[1] + inner[3] <= outer[1] + outer[3] + 1.5
    } else {
        inner[0] >= outer[0] - 1.5 && inner[0] + inner[2] <= outer[0] + outer[2] + 1.5
    }
}

fn strictly_larger_opposite_edge(outer: Rect, inner: Rect, direction: &str) -> bool {
    match direction {
        "down" => inner[1] > outer[1] + 1.5 && inner[1] + inner[3] <= outer[1] + outer[3] + 1.5,
        "up" => inner[1] >= outer[1] - 1.5 && inner[1] + inner[3] < outer[1] + outer[3] - 1.5,
        "right" => inner[0] > outer[0] + 1.5 && inner[0] + inner[2] <= outer[0] + outer[2] + 1.5,
        "left" => inner[0] >= outer[0] - 1.5 && inner[0] + inner[2] < outer[0] + outer[2] - 1.5,
        _ => false,
    }
}

fn beyond_edge(frame: Rect, direction: &str, rect: Rect) -> bool {
    if !real_size(rect) {
        return false;
    }
    let [fx, fy, fw, fh] = frame;
    let [x, y, w, h] = rect;
    match direction {
        "down" => y + h > fy + fh + 1.0,
        "up" => y < fy - 1.0,
        "right" => x + w > fx + fw + 1.0,
        "left" => x < fx - 1.0,
        _ => false,
    }
}

fn is_non_content_sliver_role(role: Option<&str>) -> bool {
    role.is_some_and(|r| NON_CONTENT_SLIVER_ROLES.contains(&r))
}

/// Which candidate to reveal so the content moves about `distance` points in
/// `direction`: for "down", the element whose bottom edge is closest to
/// `distance` below the viewport's bottom (and lies below it); "up", "left"
/// and "right" mirror this. Elements larger than the viewport along the
/// scroll axis are containers and are skipped. `None` when nothing lies
/// beyond that edge.
pub fn pick_reveal_target(
    viewport: Rect,
    direction: &str,
    distance: f64,
    candidates: &[Rect],
) -> Option<usize> {
    pick_reveal_candidates(viewport, direction, distance, candidates)
        .into_iter()
        .next()
}

/// Ordered real-frame reveal candidates past the viewport edge in `direction`
/// (up to [`MAX_BEYOND_ATTEMPTS`]). The first entry matches
/// [`pick_reveal_target`]; if it is partially visible, the closest fully
/// off-screen candidate comes next so a Chromium no-op on a partially visible
/// row can still fall through to off-screen content.
fn pick_reveal_candidates(
    viewport: Rect,
    direction: &str,
    distance: f64,
    candidates: &[Rect],
) -> Vec<usize> {
    let [vx, vy, vw, vh] = viewport;
    let mut matches: Vec<(usize, f64, bool)> = Vec::new();
    for (index, rect) in candidates.iter().enumerate() {
        let [x, y, w, h] = *rect;
        // Slivers (Chromium's clamped rows) and empty frames belong to the
        // clamped picker; an empty frame at the origin would also pass
        // "beyond" for up and left.
        if !real_size(*rect) {
            continue;
        }
        let (edge, goal, beyond, fits) = match direction {
            "down" => (y + h, vy + vh + distance, y + h > vy + vh + 1.0, h <= vh),
            "up" => (y, vy - distance, y < vy - 1.0, h <= vh),
            "right" => (x + w, vx + vw + distance, x + w > vx + vw + 1.0, w <= vw),
            "left" => (x, vx - distance, x < vx - 1.0, w <= vw),
            _ => return Vec::new(),
        };
        if !beyond || !fits {
            continue;
        }
        let gap = (edge - goal).abs();
        let fully_outside = intersect(*rect, viewport).is_none();
        matches.push((index, gap, fully_outside));
    }
    if matches.is_empty() {
        return Vec::new();
    }
    matches.sort_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
    let mut picked = Vec::with_capacity(MAX_BEYOND_ATTEMPTS);
    picked.push(matches[0].0);
    if !matches[0].2 {
        if let Some(&(index, _, _)) = matches.iter().find(|&&(_, _, outside)| outside) {
            picked.push(index);
        }
    }
    for &(index, _, _) in &matches[1..] {
        if picked.len() >= MAX_BEYOND_ATTEMPTS {
            break;
        }
        if !picked.contains(&index) {
            picked.push(index);
        }
    }
    picked
}

/// A clamped row chosen for a reveal.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClampedPick {
    /// Index into the nodes.
    pub index: usize,
    /// How many rows past the edge it is (1 = the first).
    pub rows: usize,
    /// Row pitch measured on the visible leaves.
    pub pitch: f64,
}

fn clamped_indices(
    viewport: Rect,
    direction: &str,
    nodes: &[(Rect, bool)],
    allow_non_leaf_fallback: bool,
    detect_reversed: bool,
) -> Vec<usize> {
    let mut clamped: Vec<usize> = nodes
        .iter()
        .enumerate()
        .filter(|(_, (rect, leaf))| *leaf && clamped_past(viewport, direction, *rect))
        .map(|(index, _)| index)
        .collect();
    if clamped.is_empty() && allow_non_leaf_fallback {
        // When a clamped row's children all collapsed to 0x0 frames (dropped
        // by `sliver_frame`) or traversal stopped before visiting them, only
        // the non-leaf row itself remains in `nodes`.
        clamped = nodes
            .iter()
            .enumerate()
            .filter(|(_, (rect, _))| clamped_past(viewport, direction, *rect))
            .map(|(index, _)| index)
            .collect();
    }
    let reverse = if detect_reversed {
        should_reverse_clamped(viewport, direction, nodes, &clamped)
    } else {
        matches!(direction, "up" | "left")
    };
    if reverse {
        clamped.reverse();
    }
    clamped
}

/// Whether `clamped_doc` (in document order) should be reversed so index `0` is
/// the sliver closest to the visible rows. Handles both normal document order
/// and `flex-direction: column-reverse` / `row-reverse` layouts.
fn should_reverse_clamped(
    viewport: Rect,
    direction: &str,
    nodes: &[(Rect, bool)],
    clamped_doc: &[usize],
) -> bool {
    let default_reverse = matches!(direction, "up" | "left");
    if clamped_doc.len() < 2 {
        return default_reverse;
    }
    let is_vis = |&(rect, leaf): &(Rect, bool)| leaf && real_size(rect) && contains(viewport, rect);
    let mut visible: Vec<usize> = nodes
        .iter()
        .enumerate()
        .filter(|(_, row)| is_vis(row) && strictly_inside_axis(viewport, direction, row.0))
        .map(|(index, _)| index)
        .collect();
    if visible.is_empty() {
        visible = nodes
            .iter()
            .enumerate()
            .filter(|(_, row)| is_vis(row))
            .map(|(index, _)| index)
            .collect();
    }
    if let (Some(&first_vis), Some(&last_vis)) = (visible.first(), visible.last()) {
        let first_clamped = clamped_doc[0];
        let last_clamped = *clamped_doc.last().expect("clamped_doc.len() >= 2");
        if last_clamped < first_vis {
            return true;
        }
        if first_clamped > last_vis {
            return false;
        }
        let vertical = matches!(direction, "up" | "down");
        let start = |idx: usize| {
            if vertical {
                nodes[idx].0[1]
            } else {
                nodes[idx].0[0]
            }
        };
        if (start(last_vis) - start(first_vis)).abs() > 1.0 {
            let reversed_layout = start(last_vis) < start(first_vis);
            return default_reverse ^ reversed_layout;
        }
    }
    default_reverse
}

fn clamped_row_count(
    viewport: Rect,
    direction: &str,
    distance: f64,
    nodes: &[(Rect, bool)],
    clamped_len: usize,
) -> (usize, f64) {
    let [vx, vy, vw, vh] = viewport;
    let vertical = matches!(direction, "up" | "down");
    let sliver = |r: &Rect| if vertical { r[3] <= 1.5 } else { r[2] <= 1.5 };
    // Row pitch: the median gap between the visible leaves' starts.
    let mut starts: Vec<f64> = nodes
        .iter()
        .filter(|(rect, leaf)| {
            *leaf
                && !sliver(rect)
                && rect[1] >= vy
                && rect[1] + rect[3] <= vy + vh
                && rect[0] >= vx
                && rect[0] + rect[2] <= vx + vw
        })
        .map(|(rect, _)| if vertical { rect[1] } else { rect[0] })
        .collect();
    starts.sort_by(f64::total_cmp);
    starts.dedup_by(|a, b| (*a - *b).abs() < 2.0);
    let mut gaps: Vec<f64> = starts.windows(2).map(|pair| pair[1] - pair[0]).collect();
    gaps.sort_by(f64::total_cmp);
    let pitch = gaps.get(gaps.len() / 2).copied().unwrap_or(40.0).max(8.0);
    let half = if vertical { vh } else { vw } / 2.0;
    let rows = ((distance - half) / pitch + 0.5).round().max(1.0) as usize;
    (rows.min(clamped_len), pitch)
}

/// Chromium reports an element scrolled out of view as a 1 pt sliver
/// clamped to the viewport edge, not at its real position, and its
/// AXScrollToVisible centers the element. So when nothing lies geometrically
/// beyond the edge, the off-screen content is the leaves clamped to that
/// edge, in document order, and revealing the k-th of them moves the content
/// by about half the viewport plus (k - 0.5) rows. Pick k for `distance`,
/// counting rows at the pitch of the visible leaves. `nodes` are
/// (frame, is_leaf) in document order. `None` when nothing is clamped there.
pub fn pick_clamped(
    viewport: Rect,
    direction: &str,
    distance: f64,
    nodes: &[(Rect, bool)],
) -> Option<ClampedPick> {
    let clamped = clamped_indices(viewport, direction, nodes, false, false);
    if clamped.is_empty() {
        return None;
    }
    let (rows, pitch) = clamped_row_count(viewport, direction, distance, nodes, clamped.len());
    Some(ClampedPick {
        index: clamped[rows - 1],
        rows,
        pitch,
    })
}

/// Ordered clamped-sliver reveal candidates (up to [`MAX_CLAMPED_ATTEMPTS`]).
/// Starts at the same primary pick as [`pick_clamped`] (respecting reversed
/// flex layouts when visible leaves establish adjacency), then steps outward
/// and inward by a conservative stride so a single non-scrollable sliver (a
/// 1 pt rule or hidden sentinel) does not strand the container without leaping
/// far down the list on a throttled background renderer.
fn pick_clamped_candidates(
    viewport: Rect,
    direction: &str,
    distance: f64,
    nodes: &[(Rect, bool)],
) -> Vec<usize> {
    let clamped = clamped_indices(viewport, direction, nodes, true, true);
    if clamped.is_empty() {
        return Vec::new();
    }
    let (rows, _) = clamped_row_count(viewport, direction, distance, nodes, clamped.len());
    let primary = rows - 1;
    let mut offsets = Vec::with_capacity(MAX_CLAMPED_ATTEMPTS);
    let mut push_offset = |offset: usize| {
        if offset < clamped.len()
            && offsets.len() < MAX_CLAMPED_ATTEMPTS
            && !offsets.contains(&offset)
        {
            offsets.push(offset);
        }
    };
    push_offset(primary);
    push_offset(primary.saturating_add(1));
    if primary > 0 {
        push_offset(primary - 1);
    }
    for delta in [2usize, 4] {
        push_offset(primary.saturating_add(delta));
    }
    offsets.into_iter().map(|offset| clamped[offset]).collect()
}

/// Whether `rect` is a sliver clamped to the viewport's edge in `direction`.
fn clamped_past(viewport: Rect, direction: &str, rect: Rect) -> bool {
    let [vx, vy, vw, vh] = viewport;
    let [x, y, w, h] = rect;
    match direction {
        "down" => h <= 1.5 && y >= vy + vh - 2.5,
        "up" => h <= 1.5 && y <= vy + 1.5,
        "right" => w <= 1.5 && x >= vx + vw - 2.5,
        "left" => w <= 1.5 && x <= vx + 1.5,
        _ => false,
    }
}

/// Whether a real-sized `rect` reaches `frame`'s edge in `direction`, as a
/// partially visible wrapper or tall row clipped by Chromium's `overflow`
/// container does.
fn touches_edge(frame: Rect, direction: &str, rect: Rect) -> bool {
    let [fx, fy, fw, fh] = frame;
    let [x, y, w, h] = rect;
    match direction {
        "down" => y + h >= fy + fh - 1.5,
        "up" => y <= fy + 1.5,
        "right" => x + w >= fx + fw - 1.5,
        "left" => x <= fx + 1.5,
        _ => false,
    }
}

/// A descendant with a frame, and whether it is a leaf.
struct Node<E> {
    element: E,
    rect: Rect,
    leaf: bool,
}

/// Shared frame and wall-clock budget for one [`reveal_scroll`] call across
/// candidate discovery, every candidate container, and both walk passes.
struct SearchBudget {
    remaining_frames: usize,
    deadline: Instant,
    expired: bool,
    #[cfg(test)]
    clock: Option<std::rc::Rc<std::cell::Cell<Instant>>>,
}

impl SearchBudget {
    fn new(max_frames: usize, deadline: Instant) -> Self {
        Self {
            remaining_frames: max_frames,
            deadline,
            expired: Instant::now() >= deadline,
            #[cfg(test)]
            clock: None,
        }
    }

    #[cfg(test)]
    fn with_clock(
        max_frames: usize,
        deadline: Instant,
        clock: std::rc::Rc<std::cell::Cell<Instant>>,
    ) -> Self {
        let expired = clock.get() >= deadline;
        Self {
            remaining_frames: max_frames,
            deadline,
            expired,
            clock: Some(clock),
        }
    }

    fn now(&self) -> Instant {
        #[cfg(test)]
        if let Some(clock) = &self.clock {
            return clock.get();
        }
        Instant::now()
    }

    fn is_expired(&mut self) -> bool {
        if !self.expired && self.now() >= self.deadline {
            self.expired = true;
        }
        self.expired
    }

    fn is_exhausted(&mut self) -> bool {
        self.remaining_frames == 0 || self.is_expired()
    }

    fn take_frame(&mut self) -> bool {
        if self.is_exhausted() {
            return false;
        }
        self.remaining_frames -= 1;
        true
    }
}

/// Per-element AX timeout in seconds clamped to the remaining deadline while
/// staying strictly positive so macOS never resets to the ~6 s default.
fn messaging_timeout_seconds(deadline: Instant, now: Instant) -> f32 {
    deadline.saturating_duration_since(now).as_secs_f32().clamp(
        MIN_AX_MESSAGING_TIMEOUT_SECONDS,
        AX_MESSAGING_TIMEOUT_SECONDS,
    )
}

unsafe fn set_messaging_timeout(element: AXUIElementRef, deadline: Instant) {
    let _ = AXUIElementSetMessagingTimeout(
        element,
        messaging_timeout_seconds(deadline, Instant::now()),
    );
}

/// Return indices into a slice of length `len`, probing from both ends
/// alternately and starting at `len - 1` when `from_end` is true (or `0` when
/// false). Finds overflow/clamped rows in O(1) for both normal document order
/// and `flex-direction: column-reverse` / `row-reverse` containers.
fn edge_probe_order(len: usize, from_end: bool) -> impl Iterator<Item = usize> {
    let mut left = 0usize;
    let mut right = len;
    let mut take_right = from_end;
    std::iter::from_fn(move || {
        if left >= right {
            return None;
        }
        let index = if take_right {
            right -= 1;
            right
        } else {
            let current = left;
            left += 1;
            current
        };
        take_right = !take_right;
        Some(index)
    })
}

fn is_behind(viewport: Rect, direction: &str, rect: Rect) -> bool {
    let [x, y, w, h] = rect;
    w > 0.0
        && h > 0.0
        && match direction {
            "down" => y + h < viewport[1],
            "up" => y > viewport[1] + viewport[3],
            "right" => x + w < viewport[0],
            "left" => x > viewport[0] + viewport[2],
            _ => false,
        }
}

fn max_clamped_leaves(viewport: Rect, direction: &str, distance: f64) -> usize {
    let span = if matches!(direction, "up" | "down") {
        viewport[3]
    } else {
        viewport[2]
    };
    let half = span / 2.0;
    let max_rows = ((distance - half) / 8.0 + 0.5).round().max(1.0) as usize;
    max_rows.saturating_add(CLAMPED_LEAF_BUFFER)
}

/// Skip a contiguous prefix (from the top of `items`, stored in reverse visit
/// order) of siblings matching `is_skippable` using exponential search followed
/// by binary search, turning O(N) scans across scrolled-out rows into O(log N)
/// frame reads.
///
/// Returns `(skipped_any_unread, next_cached_rect, exhausted)`. When
/// `next_cached_rect` is `Some(rect)`, it is the already-read frame of the new
/// top element `items.last()`.
fn gallop_skippable<E>(
    items: &mut Vec<E>,
    budget: &mut SearchBudget,
    frame: &impl Fn(&E) -> Option<Rect>,
    is_skippable: &impl Fn(Option<Rect>) -> bool,
) -> (bool, Option<Option<Rect>>, bool) {
    let len = items.len();
    if len < 2 {
        return (false, None, false);
    }
    // Always probe offset = 0 first so the very first unread sibling is never
    // silently dropped when a skippable run ends right before it.
    if !budget.take_frame() {
        return (false, None, true);
    }
    let first_rect = frame(&items[len - 1]);
    if !is_skippable(first_rect) {
        return (false, Some(first_rect), false);
    }
    let mut lo = 0usize;
    let mut found_skippable = false;
    let mut hi = len;
    let mut hi_rect: Option<Option<Rect>> = None;
    let mut offset = 1usize;
    while offset < len {
        if !budget.take_frame() {
            return (false, None, true);
        }
        let rect = frame(&items[len - 1 - offset]);
        if is_skippable(rect) {
            lo = offset;
            found_skippable = true;
            offset = offset.saturating_mul(2);
        } else {
            hi = offset;
            hi_rect = Some(rect);
            break;
        }
    }
    if !found_skippable {
        return (false, Some(first_rect), false);
    }
    while lo + 1 < hi {
        if !budget.take_frame() {
            return (false, None, true);
        }
        let mid = lo + (hi - lo) / 2;
        let rect = frame(&items[len - 1 - mid]);
        if is_skippable(rect) {
            lo = mid;
        } else {
            hi = mid;
            hi_rect = Some(rect);
        }
    }
    let drop_count = lo + 1;
    items.truncate(len - drop_count);
    let cached = (drop_count == hi && hi < len).then_some(hi_rect).flatten();
    (true, cached, false)
}

/// Result of one [`walk`] pass.
struct Walked<E> {
    nodes: Vec<Node<E>>,
    /// Whether at least one node was skipped in pass 1 solely because it was a
    /// repeated sliver clamped to another edge or jumped over by galloping
    /// (only set when `!from_top`).
    skipped_repeated: bool,
    /// Whether at least one visible in-view leaf was visited in this pass.
    saw_in_view: bool,
    /// Whether at least one non-edge visible leaf (strictly inside the viewport
    /// along the scroll axis, or spanning more than half the viewport) was
    /// visited, distinguishing list content from flush headers/composers.
    saw_interior_in_view: bool,
    /// Whether the walk stopped before visiting all remaining nodes (due to
    /// `MAX_NODES`, `clamped_leaf_limit`, or an exhausted shared budget).
    truncated: bool,
}

fn is_interior_in_view<E>(viewport: Rect, direction: &str, node: &Node<E>) -> bool {
    in_view(viewport, node)
        && (strictly_inside_axis(viewport, direction, node.rect)
            || main_span(node.rect, direction) > main_span(viewport, direction) * 0.5)
}

/// The descendants under `roots` that can matter for a scroll in
/// `direction`, in document order.
///
/// The walk goes the way the scroll does (`backward` for up and left, or on a
/// reversed-layout fallback pass for down and right), and passes over content
/// already scrolled out on the other side (galloping over contiguous runs in
/// O(log N) frame reads when `!from_top`). So the budget goes to the visible
/// content and then to what lies just past the edge, however long the content
/// is. With `from_top` it instead visits everything from the start of the
/// document until the budget or post-visible clamped buffer runs out.
#[allow(clippy::too_many_arguments)]
fn walk<E>(
    roots: Vec<E>,
    viewport: Rect,
    direction: &str,
    backward: bool,
    from_top: bool,
    clamped_leaf_limit: Option<usize>,
    budget: &mut SearchBudget,
    frame: impl Fn(&E) -> Option<Rect>,
    children: impl Fn(&E) -> Vec<E>,
) -> Walked<E> {
    enum Step<E> {
        /// Siblings at `depth` stored in reverse visit order (`pop()` yields
        /// the next sibling to visit). `cached_top`, when `Some`, is the
        /// already-read frame of `items.last()`.
        Siblings {
            items: Vec<E>,
            depth: usize,
            cached_top: Option<Option<Rect>>,
        },
        Keep(Node<E>),
    }
    let out_of_the_way = |rect: Rect| {
        !clamped_past(viewport, direction, rect)
            && ["up", "down", "left", "right"]
                .iter()
                .any(|edge| clamped_past(viewport, edge, rect))
    };
    let is_skippable = |rect: Option<Rect>| {
        rect.is_some_and(|r| out_of_the_way(r) || is_behind(viewport, direction, r))
    };
    let push = |stack: &mut Vec<Step<E>>, mut siblings: Vec<E>, depth: usize| {
        if siblings.is_empty() {
            return;
        }
        if !backward {
            siblings.reverse();
        }
        stack.push(Step::Siblings {
            items: siblings,
            depth,
            cached_top: None,
        });
    };
    let mut nodes = Vec::new();
    let mut stack = Vec::new();
    push(&mut stack, roots, 0);
    // Per depth, whether the sibling before was clamped to another edge, and
    // how many consecutive siblings were skipped (for galloping).
    let mut passed = [false; MAX_DEPTH];
    let mut skip_run = [0usize; MAX_DEPTH];
    let mut visited = 0usize;
    let mut clamped_leaves = 0usize;
    let mut saw_in_view = false;
    let mut saw_interior_in_view = false;
    let mut skipped_repeated = false;
    let mut stopped = false;
    while let Some(step) = stack.pop() {
        let (mut items, depth, mut cached_top) = match step {
            Step::Siblings {
                items,
                depth,
                cached_top,
            } if !stopped && visited < MAX_NODES => (items, depth, cached_top),
            Step::Siblings { .. } => {
                stopped = true;
                if !backward {
                    break;
                }
                continue;
            }
            Step::Keep(node) => {
                nodes.push(node);
                continue;
            }
        };
        let Some(element) = items.pop() else {
            continue;
        };
        // Keep empty frames: Chromium's off-screen content is zero-height slivers.
        let rect = if let Some(cached) = cached_top.take() {
            cached
        } else if budget.take_frame() {
            frame(&element)
        } else {
            stopped = true;
            if !backward {
                break;
            }
            continue;
        };
        // Only a frame with size on both axes can rule out its subtree: a
        // zero-height wrapper (floats, absolutely positioned children) can
        // report a position the content does not have. Clamped siblings in a
        // row are most likely scrolled-out rows, so only the first is searched.
        let repeated = !from_top
            && rect.is_some_and(|rect| {
                let clamped = out_of_the_way(rect);
                std::mem::replace(&mut passed[depth], clamped) && clamped
            });
        let behind = rect.is_some_and(|rect| is_behind(viewport, direction, rect));
        if behind || repeated {
            if repeated && !behind {
                skipped_repeated = true;
            }
            if !from_top {
                skip_run[depth] += 1;
                if skip_run[depth] >= 2 && items.len() >= 2 {
                    let (jumped, cached, exhausted) =
                        gallop_skippable(&mut items, budget, &frame, &is_skippable);
                    if jumped {
                        skipped_repeated = true;
                    }
                    cached_top = cached;
                    if exhausted {
                        stopped = true;
                    }
                }
            }
            if !stopped && !items.is_empty() {
                stack.push(Step::Siblings {
                    items,
                    depth,
                    cached_top,
                });
            }
            continue;
        }
        skip_run[depth] = 0;
        visited += 1;
        let (below, leaf) = if depth + 1 >= MAX_DEPTH {
            (Vec::new(), true)
        } else if budget.is_exhausted() {
            stopped = true;
            (Vec::new(), false)
        } else {
            let below = children(&element);
            let leaf = below.is_empty();
            (below, leaf)
        };
        let node = rect.map(|rect| Node {
            element,
            rect,
            leaf,
        });
        if let Some(ref kept) = node {
            if in_view(viewport, kept) {
                saw_in_view = true;
                if !saw_interior_in_view && is_interior_in_view(viewport, direction, kept) {
                    saw_interior_in_view = true;
                    // Reset so `clamped_leaf_limit` buffers a full slice of
                    // clamped leaves *after* visible content rather than
                    // counting a leading clamped run from before it.
                    clamped_leaves = 0;
                }
            }
            // Only allow early stop on `clamped_leaf_limit` after seeing
            // visible interior content; stopping earlier in a reversed-flex
            // list collects the far end of the clamped run instead of the rows
            // adjacent to the viewport.
            if saw_interior_in_view && kept.leaf && clamped_past(viewport, direction, kept.rect) {
                clamped_leaves += 1;
                if clamped_leaf_limit.is_some_and(|limit| clamped_leaves >= limit) {
                    stopped = true;
                }
            }
        }
        if !stopped && !items.is_empty() {
            stack.push(Step::Siblings {
                items,
                depth,
                cached_top: None,
            });
        }
        // Backward, a parent comes after its children; the final reverse
        // puts both in document order.
        if backward {
            stack.extend(node.map(Step::Keep));
        } else {
            nodes.extend(node);
        }
        if !stopped && !below.is_empty() {
            if let Some(first) = passed.get_mut(depth + 1) {
                *first = false;
            }
            if let Some(run) = skip_run.get_mut(depth + 1) {
                *run = 0;
            }
            push(&mut stack, below, depth + 1);
        }
    }
    if backward {
        nodes.reverse();
    }
    Walked {
        nodes,
        skipped_repeated,
        saw_in_view,
        saw_interior_in_view,
        truncated: stopped,
    }
}

/// What `search` found: the nodes, and ordered indices of candidate rows to
/// reveal among those with a real frame past the edge and among the clamped
/// ones.
struct Found<E> {
    nodes: Vec<Node<E>>,
    beyond: Vec<usize>,
    clamped: Vec<usize>,
}

/// Find the row(s) to reveal. A row that the first walk passes over by mistake
/// (or misses because of a reversed-flex container) is left to a second pass.
fn search<E>(
    roots: impl Fn() -> Vec<E>,
    viewport: Rect,
    direction: &str,
    distance: f64,
    budget: &mut SearchBudget,
    frame: impl Fn(&E) -> Option<Rect>,
    children: impl Fn(&E) -> Vec<E>,
) -> Option<Found<E>> {
    let clamped_limit = max_clamped_leaves(viewport, direction, distance);
    let initial_backward = matches!(direction, "up" | "left");
    let mut next_pass = Some((initial_backward, false));
    let mut fallback_found: Option<Found<E>> = None;
    while let Some((backward, from_top)) = next_pass.take() {
        if budget.is_exhausted() {
            return fallback_found;
        }
        let Walked {
            nodes,
            skipped_repeated,
            saw_in_view,
            saw_interior_in_view,
            truncated,
        } = walk(
            roots(),
            viewport,
            direction,
            backward,
            from_top,
            Some(clamped_limit),
            budget,
            &frame,
            &children,
        );
        let rects: Vec<Rect> = nodes.iter().map(|node| node.rect).collect();
        let rows: Vec<(Rect, bool)> = nodes.iter().map(|node| (node.rect, node.leaf)).collect();
        let beyond = pick_reveal_candidates(viewport, direction, distance, &rects);
        let raw_clamped = pick_clamped_candidates(viewport, direction, distance, &rows);
        let had_raw_clamped = !raw_clamped.is_empty();
        // When a walk truncated before reaching visible interior content, its
        // clamped nodes may be the far end of a long run (e.g. row 4,999 in a
        // `column-reverse` list), so discard them and let the fallback pass
        // approach from the opposite end.
        let clamped = if !truncated || saw_interior_in_view {
            raw_clamped
        } else {
            Vec::new()
        };
        if !beyond.is_empty() || !clamped.is_empty() {
            let found = Found {
                nodes,
                beyond,
                clamped,
            };
            // If galloping/repeated-skip ran in pass 1 and zero visible leaves
            // were found (non-monotonic virtualized DOM), save this result as a
            // fallback and let pass 2 (`from_top = true`) recover visible
            // reference leaves and any closer targets.
            if !from_top && skipped_repeated && !saw_in_view && backward == initial_backward {
                fallback_found = Some(found);
                next_pass = Some((false, true));
                continue;
            }
            return Some(found);
        }
        if !from_top && backward == initial_backward {
            if initial_backward {
                next_pass = Some((false, true));
            } else if truncated && !saw_interior_in_view && had_raw_clamped {
                // Forward pass truncated inside a leading clamped run (such as
                // a `column-reverse` list scrolled far from the newest items):
                // probe from the opposite end to locate the visible edge.
                next_pass = Some((true, false));
            } else if skipped_repeated {
                next_pass = Some((false, true));
            }
        }
    }
    fallback_found
}

fn in_view<E>(viewport: Rect, node: &Node<E>) -> bool {
    node.leaf && real_size(node.rect) && contains(viewport, node.rect)
}

fn strictly_inside_axis(viewport: Rect, direction: &str, rect: Rect) -> bool {
    if matches!(direction, "up" | "down") {
        rect[1] > viewport[1] + 2.5 && rect[1] + rect[3] < viewport[1] + viewport[3] - 2.5
    } else {
        rect[0] > viewport[0] + 2.5 && rect[0] + rect[2] < viewport[0] + viewport[2] - 2.5
    }
}

/// Choose up to three visible reference leaves spaced along the scroll axis
/// (middle first, then near-start and near-end), preferring leaves that do not
/// sit flush against the viewport's clip edges. This avoids relying solely on a
/// sticky header/footer or a partially clipped row whose origin stays pinned
/// while scrolling.
fn pick_references<E>(viewport: Rect, direction: &str, nodes: &[Node<E>]) -> Vec<usize> {
    let vertical = matches!(direction, "up" | "down");
    let mut visible: Vec<usize> = nodes
        .iter()
        .enumerate()
        .filter(|(_, node)| {
            in_view(viewport, node) && strictly_inside_axis(viewport, direction, node.rect)
        })
        .map(|(index, _)| index)
        .collect();
    if visible.is_empty() {
        visible = nodes
            .iter()
            .enumerate()
            .filter(|(_, node)| in_view(viewport, node))
            .map(|(index, _)| index)
            .collect();
    }
    if visible.is_empty() {
        return Vec::new();
    }
    let center = |index: usize| {
        let r = nodes[index].rect;
        if vertical {
            r[1] + r[3] / 2.0
        } else {
            r[0] + r[2] / 2.0
        }
    };
    visible.sort_by(|&a, &b| center(a).total_cmp(&center(b)).then_with(|| a.cmp(&b)));
    let len = visible.len();
    let mut picked = Vec::with_capacity(3);
    for pos in [len / 2, 0, len - 1] {
        let idx = visible[pos];
        if !picked.contains(&idx) {
            picked.push(idx);
        }
    }
    picked
}

/// Scroll the container under screen point `point` by about `distance`
/// points in `direction`, by revealing the element just past its edge.
/// `window` clips the container's visible area. `None` when there is no
/// scroll container under the point or the reveal moved nothing; the caller
/// then reports that background scroll is unavailable.
///
/// Chromium exposes an `overflow: auto` element as a plain group, not an
/// AXScrollArea, so the nearest scroll-role ancestor of a point inside an
/// inner scroller is the page's AXWebArea. The groups between the hit
/// element and that ancestor that clip content past their edge are tried
/// first, innermost out; the scroll-role container is the last resort. The
/// first one that moves wins.
///
/// # Safety
///
/// Performs AX calls on `pid`'s elements; call from a blocking context.
pub unsafe fn reveal_scroll(
    pid: i32,
    window_id: Option<u32>,
    point: (f64, f64),
    window: Option<Rect>,
    direction: &str,
    distance: f64,
) -> Option<RevealOutcome> {
    super::responsiveness::install_default_messaging_timeout();
    let deadline = Instant::now() + SCROLL_BUDGET;
    let mut budget = SearchBudget::new(MAX_FRAMES, deadline);
    let hit = hit_element(pid, point, deadline)?;
    if budget.is_exhausted() {
        CFRelease(hit as CFTypeRef);
        return None;
    }
    set_messaging_timeout(hit, deadline);
    // The point must land in the requested window, not another window of the
    // app stacked over it there (a second browser window, say).
    if let Some(window_id) = window_id {
        let in_window = copy_element_attr(hit, "AXWindow").map(|window| {
            set_messaging_timeout(window, deadline);
            let id = ax_get_window_id(window);
            CFRelease(window as CFTypeRef);
            id == Some(window_id)
        });
        if in_window != Some(true) || budget.is_exhausted() {
            CFRelease(hit as CFTypeRef);
            return None;
        }
    }
    let candidates = scroll_candidates(hit, window, point, direction, &mut budget);
    CFRelease(hit as CFTypeRef);
    for (container, role) in candidates {
        if budget.is_exhausted() {
            return None;
        }
        if let Some(outcome) = reveal_in(
            ax(&container),
            &role,
            window,
            direction,
            distance,
            &mut budget,
        ) {
            return Some(outcome);
        }
    }
    None
}

/// Hit-test one process's accessibility tree at a screen point with a bounded
/// messaging timeout so a hung app cannot stall the system default (~6 s).
unsafe fn hit_element(pid: i32, point: (f64, f64), deadline: Instant) -> Option<AXUIElementRef> {
    let application = AXUIElementCreateApplication(pid);
    if application.is_null() {
        return None;
    }
    set_messaging_timeout(application, deadline);
    let mut element = std::ptr::null_mut();
    let error =
        AXUIElementCopyElementAtPosition(application, point.0 as f32, point.1 as f32, &mut element);
    CFRelease(application as CFTypeRef);
    (error == kAXErrorSuccess && !element.is_null()).then_some(element)
}

/// The elements at or above `element` to try, innermost first: each group
/// inside the enclosing scroll-role hierarchy that clips content past its edge
/// in `direction`, interleaved with any nested `AXScrollArea`/`AXWebArea`
/// containers (skipping a redundant same-frame `AXScrollArea` wrapping an
/// `AXWebArea`). Empty when no scroll-role ancestor exists.
unsafe fn scroll_candidates(
    element: AXUIElementRef,
    window: Option<Rect>,
    point: (f64, f64),
    direction: &str,
    budget: &mut SearchBudget,
) -> Vec<(CFType, String)> {
    let deadline = budget.deadline;
    let start = CFType::wrap_under_get_rule(element as CFTypeRef);
    collect_scroll_candidates(
        start,
        window,
        point,
        direction,
        budget,
        |el| {
            set_messaging_timeout(ax(el), deadline);
            copy_string_attr(ax(el), "AXRole")
        },
        |el| {
            set_messaging_timeout(ax(el), deadline);
            element_screen_rect(ax(el))
        },
        |el| {
            set_messaging_timeout(ax(el), deadline);
            sliver_frame(ax(el))
        },
        |el| owned_children(ax(el), deadline),
        |el| {
            set_messaging_timeout(ax(el), deadline);
            copy_element_attr(ax(el), "AXParent")
                .map(|parent| CFType::wrap_under_create_rule(parent as CFTypeRef))
        },
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClipKind {
    /// No qualifying overflow in `direction`.
    None,
    /// Overflow evidenced by multiple distinct non-chrome clamped slivers flush
    /// at the container's edge.
    Clamped,
    /// Overflow evidenced by a real-sized non-chrome descendant extending
    /// strictly beyond the container's edge.
    Beyond,
}

#[allow(clippy::too_many_arguments)]
fn collect_scroll_candidates<E: Clone>(
    start: E,
    window: Option<Rect>,
    point: (f64, f64),
    direction: &str,
    budget: &mut SearchBudget,
    role_of: impl Fn(&E) -> Option<String>,
    rect_of: impl Fn(&E) -> Option<Rect>,
    frame_of: impl Fn(&E) -> Option<Rect>,
    children_of: impl Fn(&E) -> Vec<E>,
    parent_of: impl Fn(&E) -> Option<E>,
) -> Vec<(E, String)> {
    // Collect the ancestor chain first so we avoid descendant probing when no
    // scroll-role ancestor exists (e.g. native titlebar chrome) and discard
    // AppKit wrappers above the outermost `AXWebArea`/`AXScrollArea`.
    let mut chain: Vec<(E, String)> = Vec::new();
    let mut current = start;
    for _ in 0..MAX_ASCENT {
        if budget.is_exhausted() {
            break;
        }
        let Some(role) = role_of(&current) else {
            break;
        };
        if matches!(role.as_str(), "AXWindow" | "AXApplication") {
            break;
        }
        let next = if budget.is_exhausted() {
            None
        } else {
            parent_of(&current)
        };
        chain.push((current, role));
        let Some(parent) = next else {
            break;
        };
        current = parent;
    }
    let Some(last_container) = chain
        .iter()
        .rposition(|(_, role)| CONTAINER_ROLES.contains(&role.as_str()))
    else {
        return Vec::new();
    };
    chain.truncate(last_container + 1);

    struct Candidate {
        chain_idx: usize,
        is_container_role: bool,
        clip_kind: ClipKind,
        wraps_same_frame_web_area: bool,
    }

    let mut chain_frames: Vec<Option<Option<Rect>>> = vec![None; chain.len()];
    let read_chain_frame = |idx: usize,
                            chain: &[(E, String)],
                            frames: &mut [Option<Option<Rect>>],
                            budget: &mut SearchBudget|
     -> Option<Rect> {
        if let Some(cached) = frames[idx] {
            return cached;
        }
        let value = budget
            .take_frame()
            .then(|| rect_of(&chain[idx].0).and_then(|r| clip_to_window(r, window)))
            .flatten();
        frames[idx] = Some(value);
        value
    };

    let mut raw_candidates = Vec::new();
    // Only the immediate `AXScrollArea` wrapping an `AXWebArea` with the same
    // frame is skipped; an `overflow: auto` `AXGroup` above a full-viewport
    // iframe's `AXWebArea` may hold overflowing siblings and must still be
    // probed.
    let mut immediate_web_area_frame: Option<Rect> = None;
    let mut recent_web_area_frame: Option<Rect> = None;
    for chain_idx in 0..chain.len() {
        if budget.is_exhausted() {
            break;
        }
        let role = chain[chain_idx].1.as_str();
        if CONTAINER_ROLES.contains(&role) {
            if role == "AXScrollArea" {
                if let Some(prev) = immediate_web_area_frame.take() {
                    let clipped = read_chain_frame(chain_idx, &chain, &mut chain_frames, budget);
                    if clipped.is_some_and(|frame| same_rect(prev, frame)) {
                        continue;
                    }
                }
                recent_web_area_frame = None;
            } else if role == "AXWebArea" {
                let clipped = read_chain_frame(chain_idx, &chain, &mut chain_frames, budget);
                immediate_web_area_frame = clipped;
                recent_web_area_frame = clipped;
            } else {
                immediate_web_area_frame = None;
                recent_web_area_frame = None;
            }
            raw_candidates.push(Candidate {
                chain_idx,
                is_container_role: true,
                clip_kind: ClipKind::None,
                wraps_same_frame_web_area: false,
            });
            continue;
        }
        immediate_web_area_frame = None;
        let prev_web_frame = recent_web_area_frame.take();
        if is_non_content_sliver_role(Some(role)) {
            continue;
        }
        let Some(clipped) = read_chain_frame(chain_idx, &chain, &mut chain_frames, budget)
            .filter(|frame| real_size(*frame))
        else {
            continue;
        };
        let wraps_same_frame_web_area = prev_web_frame.is_some_and(|prev| same_rect(prev, clipped));
        let clip_kind = clips_past_edge_in(
            chain[chain_idx].0.clone(),
            clipped,
            point,
            direction,
            budget,
            &role_of,
            &frame_of,
            &children_of,
        );
        if clip_kind != ClipKind::None {
            raw_candidates.push(Candidate {
                chain_idx,
                is_container_role: false,
                clip_kind,
                wraps_same_frame_web_area,
            });
        }
    }

    // Avoid letting a partially clipped `<section>` or tall message card (whose
    // frame is simply clamped flush against an enclosing scroller's target edge
    // in the same layout pane) shadow that enclosing scroller and truncate
    // full-distance scrolls.
    let mut keep = vec![true; raw_candidates.len()];
    for i in 0..raw_candidates.len() {
        let inner = &raw_candidates[i];
        if inner.is_container_role {
            continue;
        }
        let Some(inner_frame) = chain_frames[inner.chain_idx].flatten() else {
            continue;
        };
        for outer in &raw_candidates[(i + 1)..] {
            let outer_frame = read_chain_frame(outer.chain_idx, &chain, &mut chain_frames, budget);
            if let Some(outer_frame) = outer_frame {
                let subsumes_span = if outer.is_container_role {
                    !inner.wraps_same_frame_web_area
                        && inner.clip_kind == ClipKind::Clamped
                        && strictly_larger_opposite_edge(outer_frame, inner_frame, direction)
                } else {
                    contains_on_main_axis(outer_frame, inner_frame, direction)
                };
                if same_target_edge(inner_frame, outer_frame, direction) && subsumes_span {
                    let has_sibling_pane =
                        ((inner.chain_idx + 1)..=outer.chain_idx).any(|anc_idx| {
                            let Some(anc_frame) =
                                read_chain_frame(anc_idx, &chain, &mut chain_frames, budget)
                            else {
                                return true;
                            };
                            has_disjoint_sibling_pane(
                                &chain[anc_idx].0,
                                anc_frame,
                                inner_frame,
                                point,
                                direction,
                                budget,
                                &role_of,
                                &frame_of,
                                &children_of,
                            )
                        });
                    if !has_sibling_pane {
                        keep[i] = false;
                        break;
                    }
                }
            }
            if outer.is_container_role {
                break;
            }
        }
    }

    raw_candidates
        .into_iter()
        .zip(keep)
        .filter_map(|(candidate, should_keep)| {
            should_keep.then(|| chain[candidate.chain_idx].clone())
        })
        .collect()
}

/// Whether `ancestor` has a direct real-sized child sitting beside
/// `inner_frame` on the cross axis (e.g. an adjacent sidebar or main column),
/// preventing `inner_frame` from being merged into `ancestor`.
#[allow(clippy::too_many_arguments)]
fn has_disjoint_sibling_pane<E>(
    ancestor: &E,
    ancestor_frame: Rect,
    inner_frame: Rect,
    point: (f64, f64),
    direction: &str,
    budget: &mut SearchBudget,
    role: &impl Fn(&E) -> Option<String>,
    frame: &impl Fn(&E) -> Option<Rect>,
    children: &impl Fn(&E) -> Vec<E>,
) -> bool {
    if cross_span(ancestor_frame, direction)
        < cross_span(inner_frame, direction) + MIN_SIBLING_PANE_SPAN
    {
        return false;
    }
    if budget.is_exhausted() {
        return true;
    }
    let kids = children(ancestor);
    if kids.len() < 2 {
        return false;
    }
    let mut remaining = MAX_CLIPS_SIBLINGS_WITH_TOUCHING;
    for idx in edge_probe_order(kids.len(), false) {
        if remaining == 0 {
            // A container with dozens of direct children is a list, not a
            // two-pane shell; do not treat the cap as a sibling pane.
            return false;
        }
        if !budget.take_frame() {
            return true;
        }
        remaining -= 1;
        let child = &kids[idx];
        let Some(rect) = frame(child) else {
            continue;
        };
        if !real_size(rect)
            || cross_overlaps(rect, inner_frame, direction)
            || cross_span(rect, direction) < MIN_SIBLING_PANE_SPAN
            || main_span(rect, direction) < MIN_SIBLING_PANE_SPAN
            || !overlaps_main_axis(rect, direction, point)
        {
            continue;
        }
        let spans_pane = touches_edge(ancestor_frame, direction, rect)
            || main_span(rect, direction) >= 0.5 * main_span(ancestor_frame, direction);
        if spans_pane && !is_non_content_sliver_role(role(child).as_deref()) {
            return true;
        }
    }
    false
}

/// Whether `root` (with clipped frame `root_frame`) holds real overflowing
/// content past its edge in `direction`: either a real-sized non-chrome
/// descendant lies strictly beyond that edge, or at least
/// [`MIN_CLAMPED_DESCENDANTS`] distinct non-chrome descendants are clamped
/// flush to that edge (also descending into real-sized edge-touching wrappers
/// and into a single clamped wrapper to inspect a solitary scrolled-out row).
///
/// Probes from both ends starting at the edge matching `direction` so a long
/// list scrolled near the bottom finds bottom-clamped content in O(1) instead
/// of scanning thousands of top-clamped rows, and ignores sibling panes sitting
/// beside `point` unless every sibling at that level was scanned without
/// finding a child containing `point` on both axes.
#[allow(clippy::too_many_arguments)]
fn clips_past_edge_in<E>(
    root: E,
    root_frame: Rect,
    point: (f64, f64),
    direction: &str,
    budget: &mut SearchBudget,
    role: &impl Fn(&E) -> Option<String>,
    frame: &impl Fn(&E) -> Option<Rect>,
    children: &impl Fn(&E) -> Vec<E>,
) -> ClipKind {
    let from_end = matches!(direction, "down" | "right");
    let mut remaining = MAX_CLIPS_CHECKS;
    let mut stack = vec![(
        root,
        0usize,
        overlaps_cross_axis(root_frame, direction, point),
        false,
    )];
    let mut primary_clamped_count = 0usize;
    let mut pending_single_clamped: Option<(E, usize, bool)> = None;
    while let Some((node, depth, check_cross, from_clamped_parent)) = stack.pop().or_else(|| {
        (primary_clamped_count == 1)
            .then(|| pending_single_clamped.take())
            .flatten()
            .map(|(child, child_depth, child_cross)| (child, child_depth, child_cross, true))
    }) {
        if remaining == 0 || depth >= MAX_CLIPS_DEPTH || budget.is_exhausted() {
            continue;
        }
        let kids = children(&node);
        if kids.is_empty() {
            continue;
        }
        let base_clamped = if from_clamped_parent {
            primary_clamped_count.saturating_sub(1)
        } else {
            primary_clamped_count
        };
        let mut slots: Vec<Option<E>> = kids.into_iter().map(Some).collect();
        let mut scanned_all = true;
        let mut any_contains_point = false;
        let mut level_primary_clamped = 0usize;
        let mut level_single_clamped: Option<(E, usize, bool)> = None;
        let mut sibling_column_beyond = false;
        let mut sibling_column_clamped = 0usize;
        let mut sibling_single_clamped: Option<(E, usize, bool)> = None;
        let mut primary_touching = Vec::new();
        let mut sibling_column_touching = Vec::new();
        for (scanned, idx) in edge_probe_order(slots.len(), from_end).enumerate() {
            if remaining == 0 {
                scanned_all = false;
                break;
            }
            if !primary_touching.is_empty() && scanned >= MAX_CLIPS_SIBLINGS_WITH_TOUCHING {
                scanned_all = false;
                break;
            }
            if !budget.take_frame() {
                return ClipKind::None;
            }
            remaining -= 1;
            let Some(child) = slots[idx].take() else {
                continue;
            };
            let Some(rect) = frame(&child) else {
                continue;
            };
            let cross_ok = !check_cross || overlaps_cross_axis(rect, direction, point);
            let main_ok = overlaps_main_axis(rect, direction, point);
            if check_cross && cross_ok && main_ok && real_size(rect) {
                any_contains_point = true;
            }
            let is_sibling_column = check_cross && !cross_ok && main_ok;
            let is_beyond = beyond_edge(root_frame, direction, rect);
            let is_clamped = !is_beyond && clamped_past(root_frame, direction, rect);
            let is_touching = !is_beyond
                && !is_clamped
                && depth + 1 < MAX_CLIPS_DEPTH
                && real_size(rect)
                && touches_edge(root_frame, direction, rect);
            if !(is_beyond || is_clamped || is_touching) {
                continue;
            }
            if is_non_content_sliver_role(role(&child).as_deref()) {
                continue;
            }
            if is_beyond {
                if !is_sibling_column {
                    return ClipKind::Beyond;
                }
                sibling_column_beyond = true;
                continue;
            }
            if is_clamped {
                if !is_sibling_column {
                    level_primary_clamped += 1;
                    if base_clamped + level_primary_clamped >= MIN_CLAMPED_DESCENDANTS {
                        return ClipKind::Clamped;
                    }
                    if level_primary_clamped == 1 && depth + 1 < MAX_CLIPS_DEPTH {
                        level_single_clamped = Some((child, depth + 1, check_cross && cross_ok));
                    }
                } else {
                    sibling_column_clamped += 1;
                    if sibling_column_clamped == 1 && depth + 1 < MAX_CLIPS_DEPTH {
                        sibling_single_clamped = Some((child, depth + 1, false));
                    }
                }
                continue;
            }
            if is_sibling_column {
                sibling_column_touching.push((child, depth + 1, false, false));
            } else {
                primary_touching.push((child, depth + 1, check_cross && cross_ok, false));
            }
        }
        // Only fall back to sibling-column evidence when every child at this
        // level was scanned, so sibling-pane exclusion cannot be bypassed when
        // `> MAX_CLIPS_SIBLINGS_WITH_TOUCHING` children stop the scan before a
        // later child containing `point` is checked.
        if scanned_all && !any_contains_point {
            if sibling_column_beyond {
                return ClipKind::Beyond;
            }
            level_primary_clamped += sibling_column_clamped;
            if level_single_clamped.is_none() {
                level_single_clamped = sibling_single_clamped;
            }
        }
        if from_clamped_parent {
            if level_primary_clamped >= MIN_CLAMPED_DESCENDANTS {
                return ClipKind::Clamped;
            }
            if level_primary_clamped == 1 {
                pending_single_clamped = level_single_clamped;
            }
        } else {
            primary_clamped_count += level_primary_clamped;
            if primary_clamped_count >= MIN_CLAMPED_DESCENDANTS {
                return ClipKind::Clamped;
            }
            if primary_clamped_count == 1 && pending_single_clamped.is_none() {
                pending_single_clamped = level_single_clamped;
            } else if primary_clamped_count > 1 {
                pending_single_clamped = None;
            }
        }
        if scanned_all && !any_contains_point {
            stack.extend(sibling_column_touching.into_iter().rev());
        }
        stack.extend(primary_touching.into_iter().rev());
    }
    ClipKind::None
}

/// Whether `rect`, a child of the element with `frame`, lies past that
/// frame's edge in `direction` or is a sliver clamped to that edge (how
/// Chromium reports content scrolled out of an overflow container).
pub fn past_edge(frame: Rect, direction: &str, rect: Rect) -> bool {
    let [fx, fy, fw, fh] = frame;
    let [x, y, w, h] = rect;
    let beyond = match direction {
        "down" => y + h > fy + fh + 1.0,
        "up" => y < fy - 1.0,
        "right" => x + w > fx + fw + 1.0,
        "left" => x < fx - 1.0,
        _ => false,
    };
    beyond || clamped_past(frame, direction, rect)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RevealAction {
    Applied,
    Unsupported,
    /// The AX IPC timed out or accessibility is unavailable (e.g.
    /// `kAXErrorCannotComplete` on a hung renderer); abort without sleeping or
    /// polling further candidates.
    Abort,
}

fn classify_reveal_error(err: AXError) -> RevealAction {
    if err == kAXErrorActionUnsupported
        || err == kAXErrorInvalidUIElement
        || err == kAXErrorNotImplemented
    {
        RevealAction::Unsupported
    } else if err == kAXErrorCannotComplete || err == kAXErrorAPIDisabled {
        RevealAction::Abort
    } else {
        RevealAction::Applied
    }
}

#[allow(clippy::too_many_arguments)]
fn try_reveal_candidates<E>(
    nodes: &[Node<E>],
    candidates: &[usize],
    references: &[usize],
    direction: &str,
    viewport: Rect,
    budget: &mut SearchBudget,
    mut perform: impl FnMut(&E, Instant) -> RevealAction,
    mut read_frame: impl FnMut(&E, Instant) -> Option<Rect>,
    mut sleep: impl FnMut(Duration),
) -> Option<RevealEffect> {
    let grace_deadline = budget.deadline + REVEAL_GRACE_BUDGET;
    let mut applied = 0usize;
    let mut tried_any = false;
    let mut first_applied: Option<usize> = None;
    let mut seen = Vec::new();
    let mut ref_frames = Vec::with_capacity(references.len());
    for &index in candidates {
        if seen.contains(&index) {
            continue;
        }
        seen.push(index);
        if applied >= MAX_REVEAL_ATTEMPTS {
            break;
        }
        // Give the first already-found candidate a tight grace cap past
        // `SCROLL_BUDGET`; skip fallback candidates once the budget expires.
        if tried_any {
            if budget.is_expired() {
                break;
            }
        } else if budget.now() >= grace_deadline {
            break;
        }
        // Before dispatching a fallback candidate, re-check the first applied
        // candidate so a delayed scroll on a throttled background renderer does
        // not trigger a second jump.
        if let Some(first_idx) = first_applied {
            if !budget.is_expired() {
                let first_node = &nodes[first_idx];
                let first_after = read_frame(&first_node.element, budget.deadline);
                if let Some(effect) =
                    assess_reveal(direction, viewport, first_node.rect, first_after, &[])
                {
                    return Some(effect);
                }
            }
            if budget.is_expired() {
                break;
            }
        }
        let is_first_attempt = !tried_any;
        let action_deadline = if is_first_attempt {
            grace_deadline
        } else {
            budget.deadline
        };
        tried_any = true;
        let node = &nodes[index];
        match perform(&node.element, action_deadline) {
            RevealAction::Unsupported => continue,
            RevealAction::Abort => break,
            RevealAction::Applied => {}
        }
        let is_primary = applied == 0;
        let delays = if is_primary {
            first_applied = Some(index);
            PRIMARY_REVEAL_POLL_DELAYS_MS
        } else {
            FALLBACK_REVEAL_POLL_DELAYS_MS
        };
        applied += 1;
        for (poll_idx, &delay_ms) in delays.iter().enumerate() {
            let poll_deadline = if is_primary && poll_idx == 0 {
                grace_deadline
            } else {
                budget.deadline
            };
            if (poll_idx > 0 || !is_primary) && budget.is_expired() {
                break;
            }
            let remaining = poll_deadline.saturating_duration_since(budget.now());
            if remaining.is_zero() {
                break;
            }
            sleep(Duration::from_millis(delay_ms).min(remaining));
            if budget.now() >= poll_deadline {
                break;
            }
            let after = read_frame(&node.element, poll_deadline);
            ref_frames.clear();
            for &ref_index in references {
                if budget.is_expired() {
                    break;
                }
                ref_frames.push((
                    nodes[ref_index].rect,
                    read_frame(&nodes[ref_index].element, budget.deadline),
                ));
            }
            if let Some(effect) = assess_reveal(direction, viewport, node.rect, after, &ref_frames)
            {
                return Some(effect);
            }
        }
    }
    None
}

unsafe fn reveal_in(
    container: AXUIElementRef,
    role: &str,
    window: Option<Rect>,
    direction: &str,
    distance: f64,
    budget: &mut SearchBudget,
) -> Option<RevealOutcome> {
    if !budget.take_frame() {
        return None;
    }
    let deadline = budget.deadline;
    set_messaging_timeout(container, deadline);
    let frame = element_screen_rect(container)?;
    let viewport = clip_to_window(frame, window)?;
    let found = search(
        || owned_children(container, deadline),
        viewport,
        direction,
        distance,
        budget,
        |element| {
            set_messaging_timeout(ax(element), deadline);
            sliver_frame(ax(element))
        },
        |element| owned_children(ax(element), deadline),
    )?;
    let references = pick_references(viewport, direction, &found.nodes);
    let mut candidates = found.beyond;
    candidates.extend(found.clamped);
    // A partially visible row or inert clamped sliver (e.g. a 1 pt divider)
    // can be a no-op for Chromium. Try remaining candidates only when earlier
    // reveals produced no observed change at all.
    try_reveal_candidates(
        &found.nodes,
        &candidates,
        &references,
        direction,
        viewport,
        budget,
        |element, call_deadline| {
            set_messaging_timeout(ax(element), call_deadline);
            classify_reveal_error(perform_action(ax(element), "AXScrollToVisible"))
        },
        |element, call_deadline| {
            set_messaging_timeout(ax(element), call_deadline);
            sliver_frame(ax(element))
        },
        std::thread::sleep,
    )
    .map(|effect| RevealOutcome {
        container_role: role.to_owned(),
        moved: effect.distance,
        confirmed: effect.confirmed,
    })
}

fn ax(element: &CFType) -> AXUIElementRef {
    element.as_CFTypeRef() as AXUIElementRef
}

/// The element's children, each with a bounded messaging timeout and released
/// when dropped.
unsafe fn owned_children(element: AXUIElementRef, deadline: Instant) -> Vec<CFType> {
    let timeout = messaging_timeout_seconds(deadline, Instant::now());
    let _ = AXUIElementSetMessagingTimeout(element, timeout);
    copy_children(element)
        .into_iter()
        .map(|child| {
            let _ = AXUIElementSetMessagingTimeout(child, timeout);
            CFType::wrap_under_create_rule(child as CFTypeRef)
        })
        .collect()
}

/// The element's frame when it has extent along at least one axis: a real
/// frame, or a Chromium row clamped to a scroll edge (zero height, full
/// width). A 0 x 0 frame is a hidden element, not content past an edge, so
/// it never counts as a clamped row or prunes a subtree.
unsafe fn sliver_frame(element: AXUIElementRef) -> Option<Rect> {
    element_screen_frame(element).filter(|rect| has_extent(*rect))
}

fn has_extent(rect: Rect) -> bool {
    rect[2] > 0.0 || rect[3] > 0.0
}

fn real_size(rect: Rect) -> bool {
    rect[2] > 1.5 && rect[3] > 1.5
}

fn contains(outer: Rect, inner: Rect) -> bool {
    inner[0] >= outer[0]
        && inner[1] >= outer[1]
        && inner[0] + inner[2] <= outer[0] + outer[2]
        && inner[1] + inner[3] <= outer[1] + outer[3]
}

#[derive(Debug, PartialEq)]
struct RevealEffect {
    distance: Option<f64>,
    confirmed: bool,
}

fn displacement(direction: &str, before: Rect, after: Rect) -> f64 {
    match direction {
        "down" => before[1] - after[1],
        "up" => after[1] - before[1],
        "right" => before[0] - after[0],
        _ => after[0] - before[0],
    }
}

/// None permits another reveal. A recycled target can disappear while a sticky
/// reference stays fixed, so treat lost or contradictory evidence as terminal.
fn assess_reveal(
    direction: &str,
    viewport: Rect,
    before: Rect,
    after: Option<Rect>,
    references: &[(Rect, Option<Rect>)],
) -> Option<RevealEffect> {
    let unknown = Some(RevealEffect {
        distance: None,
        confirmed: false,
    });
    let mut changed = false;
    let mut distance = None;
    for (start, end) in std::iter::once((before, after)).chain(references.iter().copied()) {
        if let Some(end) = end.filter(|r| real_size(start) && real_size(*r)) {
            let delta = displacement(direction, start, end);
            if delta < -0.5 {
                return unknown;
            }
            if delta > 0.5 {
                distance.get_or_insert(delta);
            }
            // Ignore subpixel (<= 0.5 pt) main-axis noise and pure cross-axis
            // or size jitter when both frames have real size, so a ticking
            // badge, clock, or spinner does not abort a scroll as unconfirmed.
        } else {
            changed |= end.is_none_or(|r| (0..4).any(|axis| (r[axis] - start[axis]).abs() > 0.5));
        }
    }
    // A sliver has no measurable starting position.
    let shown = !real_size(before)
        && after.is_some_and(|r| real_size(r) && intersect(r, viewport).is_some());
    if shown || distance.is_some() {
        Some(RevealEffect {
            distance,
            confirmed: true,
        })
    } else if changed {
        unknown
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VIEWPORT: Rect = [0.0, 100.0, 800.0, 500.0];

    fn row(y: f64) -> Rect {
        [10.0, y, 600.0, 40.0]
    }

    #[test]
    fn down_reveals_the_row_closest_to_the_distance_below_the_edge() {
        // Rows every 50 pt from y=100; the viewport ends at y=600.
        let rows: Vec<Rect> = (0..30).map(|i| row(100.0 + 50.0 * i as f64)).collect();
        let picked = pick_reveal_target(VIEWPORT, "down", 360.0, &rows).unwrap();
        // Goal: a bottom edge at 960. Row 17 spans 950-990, row 16 900-940.
        assert_eq!(rows[picked], row(900.0));
    }

    #[test]
    fn up_left_and_right_mirror_down() {
        let rows: Vec<Rect> = (-10..10).map(|i| row(100.0 + 50.0 * i as f64)).collect();
        let picked = pick_reveal_target(VIEWPORT, "up", 120.0, &rows).unwrap();
        assert_eq!(
            rows[picked],
            row(0.0),
            "top edge closest to 100 - 120 = -20"
        );

        let columns: Vec<Rect> = (0..20)
            .map(|i| [100.0 * i as f64, 200.0, 90.0, 40.0])
            .collect();
        let right = pick_reveal_target(VIEWPORT, "right", 120.0, &columns).unwrap();
        assert_eq!(columns[right][0], 800.0);
        assert_eq!(pick_reveal_target(VIEWPORT, "left", 120.0, &columns), None);
    }

    #[test]
    fn without_candidates_beyond_the_viewport_nothing_is_picked() {
        let visible = vec![row(120.0), row(300.0), row(550.0)];
        assert_eq!(pick_reveal_target(VIEWPORT, "down", 120.0, &visible), None);
        // A page-sized wrapper reaching past the edge is not a target.
        let wrapper = vec![[0.0, 100.0, 800.0, 3000.0]];
        assert_eq!(pick_reveal_target(VIEWPORT, "down", 120.0, &wrapper), None);
        assert_eq!(
            pick_reveal_target(VIEWPORT, "sideways", 120.0, &[row(900.0)]),
            None
        );
    }

    #[test]
    fn slivers_and_empty_frames_are_never_a_real_reveal_target() {
        // An empty frame at the origin would read as content above and left
        // of any viewport; a sliver belongs to the clamped picker.
        let viewport = [0.0, 100.0, 800.0, 400.0];
        // An empty frame at the origin, and 1 pt / 0 pt slivers clamped past
        // the bottom (y=500) and above the top (y=100) of the viewport.
        let placeholders = vec![
            [0.0, 0.0, 0.0, 0.0],
            [0.0, 500.0, 800.0, 1.0],
            [0.0, 500.0, 800.0, 0.0],
            [0.0, 99.0, 800.0, 1.0],
        ];
        for direction in ["up", "down", "left", "right"] {
            assert_eq!(
                pick_reveal_target(viewport, direction, 120.0, &placeholders),
                None,
                "{direction}"
            );
        }
    }

    #[test]
    fn a_hidden_empty_frame_has_no_extent_but_a_clamped_row_does() {
        assert!(!has_extent([0.0, 0.0, 0.0, 0.0]));
        assert!(has_extent([438.0, 1692.0, 321.0, 0.0]));
        assert!(has_extent([10.0, 20.0, 0.0, 30.0]));
    }

    #[test]
    fn zero_height_clamped_rows_are_slivers_too() {
        // Brave (Chromium) on macOS 26.7 reports rows past the bottom of a
        // page as zero-height frames at the viewport's bottom edge (y=1692
        // for a viewport ending at 1692), not 1 pt slivers. These frames
        // must reach the picker (`element_screen_frame` keeps them).
        let mut nodes: Vec<(Rect, bool)> = (0..20)
            .map(|i| ([438.0, 91.0 + 34.0 * i as f64, 321.0, 19.0], true))
            .collect();
        let first_clamped = nodes.len();
        for _ in 0..28 {
            nodes.push(([438.0, 1692.0, 321.0, 0.0], true));
        }
        let viewport = [418.0, 71.0, 1651.0, 1621.0];
        let pick = pick_clamped(viewport, "down", 600.0, &nodes).unwrap();
        assert_eq!(pick.index, first_clamped);
    }

    #[test]
    fn clamped_slivers_count_as_the_content_past_the_edge() {
        // What Chromium reported live: rows past the viewport bottom (y=890)
        // as 1 pt slivers at y=889; visible rows every 45 pt.
        let mut nodes: Vec<(Rect, bool)> = (0..13)
            .map(|i| ([518.0, 301.0 + 45.0 * i as f64, 600.0, 41.0], true))
            .collect();
        nodes.push(([518.0, 300.0, 700.0, 590.0], false)); // the list itself
        let first_clamped = nodes.len();
        for _ in 0..100 {
            nodes.push(([518.0, 889.0, 600.0, 1.0], true));
        }
        let viewport = [500.0, 290.0, 800.0, 600.0];
        // Revealing centers the row: 360 pt is half the 600 pt viewport plus
        // about 1.5 rows of 45 pt, so the 2nd row past the edge.
        let pick = pick_clamped(viewport, "down", 360.0, &nodes).unwrap();
        assert_eq!(
            (pick.index, pick.rows, pick.pitch),
            (first_clamped + 1, 2, 45.0)
        );
        // A page down (600 pt) is about 7 rows on.
        assert_eq!(
            pick_clamped(viewport, "down", 600.0, &nodes).unwrap().rows,
            7
        );
        // A distance past the content picks the last row.
        let far = pick_clamped(viewport, "down", 100_000.0, &nodes).unwrap();
        assert_eq!(far.index, first_clamped + 99);
        // Nothing clamped at the top edge: at the start already.
        assert_eq!(pick_clamped(viewport, "up", 360.0, &nodes), None);
        // Up counts from the nearest sliver above, the last in document order;
        // a short distance still reveals at least the nearest row.
        let mut above: Vec<(Rect, bool)> =
            (0..5).map(|_| ([518.0, 290.0, 600.0, 1.0], true)).collect();
        above.extend((0..13).map(|i| ([518.0, 301.0 + 45.0 * i as f64, 600.0, 41.0], true)));
        assert_eq!(pick_clamped(viewport, "up", 90.0, &above).unwrap().index, 4);
        assert_eq!(
            pick_clamped(viewport, "up", 480.0, &above).unwrap().index,
            0
        );
    }

    #[test]
    fn recycled_target_does_not_retry_or_assume_direction() {
        let sticky = row(100.0);
        let target = row(650.0);
        let check =
            |after| assess_reveal("down", VIEWPORT, target, None, &[(sticky, after)]).unwrap();
        for after in [
            Some(sticky),
            None,
            Some(row(150.0)),
            Some([20.0, 100.0, 600.0, 40.0]),
        ] {
            assert!(!check(after).confirmed);
        }
        assert_eq!(check(Some(row(80.0))).distance, Some(20.0));
    }

    #[test]
    fn conflicting_target_and_reference_motion_stops_without_confirming() {
        let effect = assess_reveal(
            "down",
            VIEWPORT,
            row(650.0),
            Some(row(550.0)),
            &[(row(300.0), Some(row(350.0)))],
        )
        .unwrap();
        assert!(!effect.confirmed);
        assert_eq!(effect.distance, None);
    }

    #[test]
    fn clamped_target_only_reports_a_measured_distance() {
        let edge = [10.0, 600.0, 600.0, 0.0];
        assert_eq!(assess_reveal("down", VIEWPORT, edge, Some(edge), &[]), None);
        let shown = assess_reveal("down", VIEWPORT, edge, Some(row(350.0)), &[]).unwrap();
        assert!(shown.confirmed);
        assert_eq!(shown.distance, None);
        assert!(
            !assess_reveal("down", VIEWPORT, edge, None, &[])
                .unwrap()
                .confirmed
        );
    }

    #[test]
    fn intersect_clips_to_the_window() {
        assert_eq!(
            intersect([0.0, 0.0, 1000.0, 3000.0], [10.0, 50.0, 800.0, 600.0]),
            Some([10.0, 50.0, 800.0, 600.0])
        );
        assert_eq!(
            intersect([0.0, 0.0, 10.0, 10.0], [20.0, 20.0, 5.0, 5.0]),
            None
        );
    }
    #[test]
    fn a_child_past_or_clamped_to_the_edge_marks_an_inner_scroller() {
        let frame = [0.0, 100.0, 300.0, 128.0];
        // A row below the visible area, and Chromium's 1 pt sliver clamped
        // to the bottom edge for a row scrolled out of view.
        assert!(past_edge(frame, "down", [0.0, 240.0, 300.0, 16.0]));
        assert!(past_edge(frame, "down", [0.0, 227.0, 300.0, 1.0]));
        // A visible row inside the frame is not.
        assert!(!past_edge(frame, "down", [0.0, 110.0, 300.0, 16.0]));
        // At the top nothing is above; a row above marks it for "up".
        assert!(!past_edge(frame, "up", [0.0, 110.0, 300.0, 16.0]));
        assert!(past_edge(frame, "up", [0.0, 60.0, 300.0, 16.0]));
        assert!(past_edge(frame, "right", [250.0, 110.0, 100.0, 16.0]));
        assert!(!past_edge(frame, "left", [0.0, 110.0, 300.0, 16.0]));
    }

    /// Ids of a page as Chromium reports it: a header, a list of rows and a
    /// composer fixed over its end. Each row holds `LEAVES` leaves, and a
    /// row out of view is a sliver clamped to the viewport's edge.
    const HEADER: usize = 0;
    const COMPOSER: usize = 1;
    const LIST: usize = 2;
    const FIRST_ROW: usize = 3;
    const LEAVES: usize = 30;
    const PER_PAGE: usize = 9;

    /// How many rows past the edge a short scroll reveals, with `above` and
    /// `below` rows out of view.
    fn revealed_row(above: usize, below: usize, direction: &str) -> usize {
        let rows = above + PER_PAGE + below;
        let frame = |id: &usize| {
            let [x, y, w, h] = VIEWPORT;
            Some(match *id {
                HEADER => [x, y, w, 20.0],
                COMPOSER => [x, y + h - 30.0, w, 30.0],
                LIST => VIEWPORT,
                id => match (id - FIRST_ROW) % rows {
                    row if row < above => [x, y, w, 1.0],
                    row if row >= above + PER_PAGE => [x, y + h, w, 0.0],
                    row => self::row(125.0 + 50.0 * (row - above) as f64),
                },
            })
        };
        let children = |id: &usize| match *id {
            LIST => (FIRST_ROW..FIRST_ROW + rows).collect(),
            id if (FIRST_ROW..FIRST_ROW + rows).contains(&id) => {
                (1..=LEAVES).map(|leaf| id + leaf * rows).collect()
            }
            _ => Vec::new(),
        };
        let roots = || vec![HEADER, LIST, COMPOSER];
        let found = search(
            roots,
            VIEWPORT,
            direction,
            300.0,
            &mut full_budget(),
            frame,
            children,
        )
        .unwrap();
        let row = (found.nodes[*found.clamped.first().unwrap()].element - FIRST_ROW) % rows;
        match direction {
            "up" => above - row,
            _ => row + 1 - above - PER_PAGE,
        }
    }

    fn full_budget() -> SearchBudget {
        let now = Instant::now();
        SearchBudget::with_clock(
            MAX_FRAMES,
            now + SCROLL_BUDGET,
            std::rc::Rc::new(std::cell::Cell::new(now)),
        )
    }

    #[test]
    fn the_row_next_to_the_edge_is_revealed_however_long_the_page_is() {
        for (above, below) in [(10, 10), (5_000, 5_000), (5_000, 3), (3, 5_000)] {
            for direction in ["up", "down"] {
                assert_eq!(
                    revealed_row(above, below, direction),
                    1,
                    "{direction} with {above} rows above and {below} below"
                );
            }
        }
    }

    #[test]
    fn an_empty_wrapper_after_a_scrolled_out_heading_is_still_searched() {
        // Both are clamped to the top edge, and the wrapper's absolutely
        // positioned rows are in view and past the bottom.
        const HEADING: usize = 100;
        const WRAPPER: usize = 101;
        let frame = |id: &usize| {
            Some(match *id {
                HEADING | WRAPPER => [0.0, 100.0, 800.0, 0.0],
                id => row(50.0 + 50.0 * id as f64),
            })
        };
        let children = |id: &usize| match *id {
            WRAPPER => (1..=20).collect(),
            _ => Vec::new(),
        };
        let roots = || vec![HEADING, WRAPPER];
        let found = search(
            roots,
            VIEWPORT,
            "down",
            120.0,
            &mut full_budget(),
            frame,
            children,
        )
        .unwrap();
        assert_eq!(found.nodes[*found.beyond.first().unwrap()].rect, row(700.0));
    }

    #[test]
    fn a_tall_board_scrolls_sideways_to_the_next_column() {
        // Ten columns of 2,000 cards: three off to the left, four in view,
        // three off to the right. Cards below the fold are clamped.
        const COLUMNS: usize = 10;
        let frame = |id: &usize| {
            let [x, y, w, h] = VIEWPORT;
            let (column, card) = (id % COLUMNS, id / COLUMNS);
            let (left, width) = match column {
                0..=2 => (x, 0.0),
                3..=6 => (x + 200.0 * (column - 3) as f64, 190.0),
                _ => (x + w, 0.0),
            };
            Some(match card {
                0 => [left, y, width, h],
                1..=9 => [left, y + 50.0 * card as f64, width, 40.0],
                _ => [left, y + h, width, 0.0],
            })
        };
        let children = |id: &usize| match *id {
            id if id < COLUMNS => (1..=2_000).map(|card| id + card * COLUMNS).collect(),
            _ => Vec::new(),
        };
        let revealed = |direction| {
            let roots = || (0..COLUMNS).collect();
            let found = search(
                roots,
                VIEWPORT,
                direction,
                300.0,
                &mut full_budget(),
                frame,
                children,
            )
            .unwrap();
            found.nodes[*found.clamped.first().unwrap()].element % COLUMNS
        };
        assert_eq!(revealed("left"), 2);
        assert_eq!(revealed("right"), 7);
    }

    #[test]
    fn a_search_that_never_reaches_the_visible_rows_does_not_guess() {
        // The view is past the reach of both walks: 5,000 rows above it, and
        // after it 5,000 real rows of another pane that count as in view.
        let frame = |id: &usize| {
            Some(match *id {
                id if id < 5_000 => [0.0, 100.0, 800.0, 1.0],
                _ => row(300.0),
            })
        };
        let roots = || (0..10_000).collect();
        let found = search(
            roots,
            VIEWPORT,
            "up",
            300.0,
            &mut full_budget(),
            frame,
            |_| Vec::new(),
        );
        assert!(found.is_none());
    }

    #[test]
    fn shared_frame_budget_halts_traversal_across_passes_and_containers() {
        use std::cell::Cell;
        use std::rc::Rc;

        let now = Instant::now();
        let clock = Rc::new(Cell::new(now));

        // Container 1 walks "up" (two passes): 6 frames in pass 1 leave 4 for pass 2.
        let mut budget = SearchBudget::with_clock(10, now + SCROLL_BUDGET, Rc::clone(&clock));
        let roots_calls = Cell::new(0);
        let frame_calls = Cell::new(0);
        let found = search(
            || {
                roots_calls.set(roots_calls.get() + 1);
                (0..6).collect()
            },
            VIEWPORT,
            "up",
            300.0,
            &mut budget,
            |_| {
                frame_calls.set(frame_calls.get() + 1);
                Some(row(300.0))
            },
            |_| Vec::new(),
        );
        assert!(found.is_none());
        assert_eq!(roots_calls.get(), 2);
        assert_eq!(frame_calls.get(), 10);
        assert_eq!(budget.remaining_frames, 0);

        // Container 2 shares the exhausted budget and does not even read roots.
        let c2_roots = Cell::new(0);
        let c2_frames = Cell::new(0);
        let found = search(
            || {
                c2_roots.set(c2_roots.get() + 1);
                vec![0]
            },
            VIEWPORT,
            "down",
            300.0,
            &mut budget,
            |_| {
                c2_frames.set(c2_frames.get() + 1);
                Some(row(700.0))
            },
            |_| Vec::new(),
        );
        assert!(found.is_none());
        assert_eq!(c2_roots.get(), 0);
        assert_eq!(c2_frames.get(), 0);

        // Exhausting the budget in pass 1 skips pass 2 without calling roots again.
        let mut exact = SearchBudget::with_clock(6, now + SCROLL_BUDGET, Rc::clone(&clock));
        let exact_roots = Cell::new(0);
        let exact_frames = Cell::new(0);
        let found = search(
            || {
                exact_roots.set(exact_roots.get() + 1);
                (0..6).collect()
            },
            VIEWPORT,
            "up",
            300.0,
            &mut exact,
            |_| {
                exact_frames.set(exact_frames.get() + 1);
                Some(row(300.0))
            },
            |_| Vec::new(),
        );
        assert!(found.is_none());
        assert_eq!(exact_roots.get(), 1);
        assert_eq!(exact_frames.get(), 6);

        // Partial budget carries from container 1 into container 2.
        let mut shared = SearchBudget::with_clock(5, now + SCROLL_BUDGET, clock);
        let total_frames = Cell::new(0);
        assert!(search(
            || (0..3).collect(),
            VIEWPORT,
            "down",
            300.0,
            &mut shared,
            |_| {
                total_frames.set(total_frames.get() + 1);
                Some(row(300.0))
            },
            |_| Vec::new(),
        )
        .is_none());
        assert_eq!(total_frames.get(), 3);
        assert_eq!(shared.remaining_frames, 2);

        assert!(search(
            || (0..5).collect(),
            VIEWPORT,
            "down",
            300.0,
            &mut shared,
            |_| {
                total_frames.set(total_frames.get() + 1);
                Some(row(300.0))
            },
            |_| Vec::new(),
        )
        .is_none());
        assert_eq!(total_frames.get(), 5);
        assert_eq!(shared.remaining_frames, 0);
    }

    #[test]
    fn shared_deadline_halts_traversal_mid_walk_and_across_containers() {
        use std::cell::Cell;
        use std::rc::Rc;

        let start = Instant::now();
        let deadline = start + SCROLL_BUDGET;
        let clock = Rc::new(Cell::new(start));
        let mut budget = SearchBudget::with_clock(100, deadline, Rc::clone(&clock));

        let roots_calls = Cell::new(0);
        let frame_calls = Cell::new(0);
        let children_calls = Cell::new(0);
        let found = search(
            || {
                roots_calls.set(roots_calls.get() + 1);
                (0..10).collect()
            },
            VIEWPORT,
            "up",
            300.0,
            &mut budget,
            |_| {
                let n = frame_calls.get() + 1;
                frame_calls.set(n);
                if n == 3 {
                    clock.set(deadline);
                }
                Some(row(300.0))
            },
            |_| {
                children_calls.set(children_calls.get() + 1);
                Vec::new()
            },
        );
        assert!(found.is_none());
        assert_eq!(roots_calls.get(), 1, "pass 2 must not run after deadline");
        assert_eq!(frame_calls.get(), 3);
        assert_eq!(
            children_calls.get(),
            2,
            "children must not be queried after the frame call expires the deadline"
        );
        assert_eq!(budget.remaining_frames, 97);
        assert!(budget.is_expired());

        // Subsequent container sharing the expired budget is skipped immediately.
        let c2_roots = Cell::new(0);
        let c2_frames = Cell::new(0);
        assert!(search(
            || {
                c2_roots.set(c2_roots.get() + 1);
                vec![0]
            },
            VIEWPORT,
            "down",
            300.0,
            &mut budget,
            |_| {
                c2_frames.set(c2_frames.get() + 1);
                Some(row(700.0))
            },
            |_| Vec::new(),
        )
        .is_none());
        assert_eq!(c2_roots.get(), 0);
        assert_eq!(c2_frames.get(), 0);

        // Real-clock budget already at its deadline reads nothing.
        let mut expired = SearchBudget::new(100, Instant::now());
        let expired_roots = Cell::new(0);
        let expired_frames = Cell::new(0);
        assert!(search(
            || {
                expired_roots.set(expired_roots.get() + 1);
                vec![0]
            },
            VIEWPORT,
            "down",
            300.0,
            &mut expired,
            |_| {
                expired_frames.set(expired_frames.get() + 1);
                Some(row(700.0))
            },
            |_| Vec::new(),
        )
        .is_none());
        assert_eq!(expired_roots.get(), 0);
        assert_eq!(expired_frames.get(), 0);
    }

    #[test]
    fn forward_pass_without_repeated_nodes_skips_pass_two() {
        use std::cell::Cell;

        let visible = |_: &usize| Some(row(300.0));
        for direction in ["down", "right"] {
            let roots_calls = Cell::new(0);
            assert!(search(
                || {
                    roots_calls.set(roots_calls.get() + 1);
                    (0..4).collect()
                },
                VIEWPORT,
                direction,
                300.0,
                &mut full_budget(),
                visible,
                |_| Vec::new(),
            )
            .is_none());
            assert_eq!(roots_calls.get(), 1, "{direction}: visible-only rows");

            // A single clamped sliver on the opposite edge is searched, not skipped.
            let single_clamped = |id: &usize| {
                Some(if *id == 0 {
                    if direction == "down" {
                        [0.0, 100.0, 800.0, 0.0]
                    } else {
                        [0.0, 100.0, 0.0, 500.0]
                    }
                } else {
                    row(300.0)
                })
            };
            let roots_calls = Cell::new(0);
            assert!(search(
                || {
                    roots_calls.set(roots_calls.get() + 1);
                    (0..3).collect()
                },
                VIEWPORT,
                direction,
                300.0,
                &mut full_budget(),
                single_clamped,
                |_| Vec::new(),
            )
            .is_none());
            assert_eq!(roots_calls.get(), 1, "{direction}: single opposite sliver");

            // Two thin rows strictly behind the viewport are skipped by `behind`,
            // which `from_top = true` also skips, so pass 2 stays redundant.
            let behind_sliver = if direction == "down" {
                [0.0, 50.0, 800.0, 1.0]
            } else {
                [-50.0, 100.0, 1.0, 500.0]
            };
            let roots_calls = Cell::new(0);
            assert!(search(
                || {
                    roots_calls.set(roots_calls.get() + 1);
                    vec![0, 1]
                },
                VIEWPORT,
                direction,
                300.0,
                &mut full_budget(),
                |_| Some(behind_sliver),
                |_| Vec::new(),
            )
            .is_none());
            assert_eq!(roots_calls.get(), 1, "{direction}: behind-viewport slivers");
        }
    }

    #[test]
    fn pass_two_still_runs_after_repeated_skip_or_backward_pass() {
        use std::cell::Cell;

        // Forward pass that skips a repeated opposite-edge sliver runs pass 2.
        for direction in ["down", "right"] {
            let opposite = if direction == "down" {
                [0.0, 100.0, 800.0, 0.0]
            } else {
                [0.0, 100.0, 0.0, 500.0]
            };
            let roots_calls = Cell::new(0);
            assert!(search(
                || {
                    roots_calls.set(roots_calls.get() + 1);
                    vec![0, 1]
                },
                VIEWPORT,
                direction,
                300.0,
                &mut full_budget(),
                |_| Some(opposite),
                |_| Vec::new(),
            )
            .is_none());
            assert_eq!(roots_calls.get(), 2, "{direction}: repeated sliver skipped");
        }

        // Backward pass (up/left) still runs pass 2 even with zero repeated skips.
        for direction in ["up", "left"] {
            let roots_calls = Cell::new(0);
            assert!(search(
                || {
                    roots_calls.set(roots_calls.get() + 1);
                    (0..4).collect()
                },
                VIEWPORT,
                direction,
                300.0,
                &mut full_budget(),
                |_| Some(row(300.0)),
                |_| Vec::new(),
            )
            .is_none());
            assert_eq!(roots_calls.get(), 2, "{direction}: backward first pass");
        }
    }

    #[test]
    fn messaging_timeout_stays_bounded_and_nonzero() {
        let start = Instant::now();
        assert_eq!(
            messaging_timeout_seconds(start + Duration::from_secs(3), start),
            AX_MESSAGING_TIMEOUT_SECONDS
        );
        assert!(
            (messaging_timeout_seconds(start + Duration::from_millis(100), start) - 0.1).abs()
                < 1e-6
        );
        assert_eq!(
            messaging_timeout_seconds(start + Duration::from_millis(1), start),
            MIN_AX_MESSAGING_TIMEOUT_SECONDS
        );
        assert_eq!(
            messaging_timeout_seconds(start, start),
            MIN_AX_MESSAGING_TIMEOUT_SECONDS
        );
        assert_eq!(
            messaging_timeout_seconds(start, start + Duration::from_secs(1)),
            MIN_AX_MESSAGING_TIMEOUT_SECONDS
        );
    }

    #[test]
    fn edge_probe_order_alternates_from_the_requested_end() {
        assert_eq!(
            edge_probe_order(5, false).collect::<Vec<_>>(),
            vec![0, 4, 1, 3, 2]
        );
        assert_eq!(
            edge_probe_order(5, true).collect::<Vec<_>>(),
            vec![4, 0, 3, 1, 2]
        );
        assert_eq!(edge_probe_order(1, true).collect::<Vec<_>>(), vec![0]);
        assert!(edge_probe_order(0, false).next().is_none());
    }

    #[test]
    fn clips_past_edge_finds_clamped_descendants_inside_clipped_sections_and_tall_messages() {
        // Inner chat scroller ending at y=700 above a composer, inside an
        // AXWebArea ending at y=800.
        let scroller_frame = [200.0, 100.0, 600.0, 600.0];
        const SCROLLER: usize = 0;
        const OLDER_SECTION: usize = 1;
        const NEWER_SECTION: usize = 2;
        const OLDER_MSG: usize = 3;
        const NEWER_VISIBLE: usize = 4;
        const NEWER_CLAMPED_1: usize = 5;
        const NEWER_CLAMPED_2: usize = 6;
        const OLDER_CLAMPED_1: usize = 7;
        const OLDER_CLAMPED_2: usize = 8;

        let group_role = |_: &usize| Some("AXGroup".to_owned());
        let frame = |id: &usize| {
            Some(match *id {
                SCROLLER => scroller_frame,
                // Clipped flush at the top edge (y=100), ending inside scroller (y=450).
                OLDER_SECTION => [200.0, 100.0, 600.0, 350.0],
                // Clipped flush at the bottom edge (y=700), neither > 701 nor a sliver.
                NEWER_SECTION => [200.0, 450.0, 600.0, 250.0],
                OLDER_CLAMPED_1 | OLDER_CLAMPED_2 => [220.0, 100.0, 560.0, 0.0],
                OLDER_MSG => [220.0, 300.0, 560.0, 60.0],
                NEWER_VISIBLE => [220.0, 470.0, 560.0, 60.0],
                NEWER_CLAMPED_1 | NEWER_CLAMPED_2 => [220.0, 700.0, 560.0, 0.0],
                _ => return None,
            })
        };
        let children = |id: &usize| match *id {
            SCROLLER => vec![OLDER_SECTION, NEWER_SECTION],
            OLDER_SECTION => vec![OLDER_CLAMPED_1, OLDER_CLAMPED_2, OLDER_MSG],
            NEWER_SECTION => vec![NEWER_VISIBLE, NEWER_CLAMPED_1, NEWER_CLAMPED_2],
            _ => Vec::new(),
        };

        // After scrolling up, the hit point sits in OLDER_SECTION (y=330).
        // Both directions must recognize SCROLLER as clipping content.
        assert_eq!(
            clips_past_edge_in(
                SCROLLER,
                scroller_frame,
                (500.0, 330.0),
                "down",
                &mut full_budget(),
                &group_role,
                &frame,
                &children,
            ),
            ClipKind::Clamped
        );
        assert_eq!(
            clips_past_edge_in(
                SCROLLER,
                scroller_frame,
                (500.0, 330.0),
                "up",
                &mut full_budget(),
                &group_role,
                &frame,
                &children,
            ),
            ClipKind::Clamped
        );
        // Without clamped descendants, a section ending cleanly at the edge is
        // not mistaken for a clipped container.
        let no_clamped_children = |id: &usize| match *id {
            SCROLLER => vec![OLDER_SECTION, NEWER_SECTION],
            OLDER_SECTION => vec![OLDER_MSG],
            NEWER_SECTION => vec![NEWER_VISIBLE],
            _ => Vec::new(),
        };
        assert_eq!(
            clips_past_edge_in(
                SCROLLER,
                scroller_frame,
                (500.0, 330.0),
                "down",
                &mut full_budget(),
                &group_role,
                &frame,
                &no_clamped_children,
            ),
            ClipKind::None
        );
        assert_eq!(
            clips_past_edge_in(
                SCROLLER,
                scroller_frame,
                (500.0, 330.0),
                "up",
                &mut full_budget(),
                &group_role,
                &frame,
                &no_clamped_children,
            ),
            ClipKind::None
        );
    }

    #[test]
    fn clips_past_edge_handles_padding_hits_short_bubbles_and_excludes_sibling_panes() {
        const SHELL: usize = 0;
        const SIDEBAR: usize = 1;
        const SIDEBAR_CLAMPED_1: usize = 2;
        const SIDEBAR_CLAMPED_2: usize = 8;
        const MAIN: usize = 3;
        const SCROLLER: usize = 4;
        const BANNER: usize = 5;
        const WRAPPER: usize = 6;
        const SHORT_USER_BUBBLE: usize = 7;
        const BUBBLE_TEXT: usize = 9;
        const BUBBLE_TIME: usize = 10;

        let group_role = |_: &usize| Some("AXGroup".to_owned());
        let shell_frame = [0.0, 40.0, 1200.0, 760.0];
        let scroller_frame = [250.0, 100.0, 950.0, 600.0];
        let frame = |id: &usize| {
            Some(match *id {
                SHELL => shell_frame,
                SIDEBAR => [0.0, 40.0, 250.0, 760.0],
                SIDEBAR_CLAMPED_1 | SIDEBAR_CLAMPED_2 => [10.0, 800.0, 230.0, 0.0],
                MAIN => [250.0, 40.0, 950.0, 760.0],
                SCROLLER => scroller_frame,
                BANNER => [250.0, 100.0, 950.0, 40.0],
                WRAPPER => [400.0, 140.0, 600.0, 560.0],
                // Right-aligned short user message bubble clamped at scroller bottom
                // (with two inner clamped descendants: text + timestamp).
                SHORT_USER_BUBBLE | BUBBLE_TEXT | BUBBLE_TIME => [900.0, 700.0, 60.0, 0.0],
                _ => return None,
            })
        };
        let children = |id: &usize| match *id {
            SHELL => vec![SIDEBAR, MAIN],
            SIDEBAR => vec![SIDEBAR_CLAMPED_1, SIDEBAR_CLAMPED_2],
            MAIN => vec![SCROLLER],
            SCROLLER => vec![BANNER, WRAPPER],
            WRAPPER => vec![SHORT_USER_BUBBLE],
            SHORT_USER_BUBBLE => vec![BUBBLE_TEXT, BUBBLE_TIME],
            _ => Vec::new(),
        };

        // Point in the chat pane (even in SCROLLER's left padding at x=300,
        // outside WRAPPER and above SHORT_USER_BUBBLE) still finds WRAPPER and
        // the short right-aligned bubble.
        assert_eq!(
            clips_past_edge_in(
                SCROLLER,
                scroller_frame,
                (300.0, 400.0),
                "down",
                &mut full_budget(),
                &group_role,
                &frame,
                &children,
            ),
            ClipKind::Clamped
        );
        // Point inside MAIN (x=600, y=400) does not falsely treat SHELL as
        // clipping because of the adjacent SIDEBAR column.
        assert_eq!(
            clips_past_edge_in(
                SHELL,
                shell_frame,
                (600.0, 400.0),
                "down",
                &mut full_budget(),
                &group_role,
                &frame,
                &children,
            ),
            ClipKind::None
        );
        // Point inside SIDEBAR itself (x=100, y=400) does detect SIDEBAR.
        assert_eq!(
            clips_past_edge_in(
                SHELL,
                shell_frame,
                (100.0, 400.0),
                "down",
                &mut full_budget(),
                &group_role,
                &frame,
                &children,
            ),
            ClipKind::Clamped
        );
    }

    #[test]
    fn clips_past_edge_is_fast_in_both_directions_and_bounded_at_end() {
        use std::cell::Cell;

        let group_role = |_: &usize| Some("AXGroup".to_owned());
        let scroller_frame = [0.0, 100.0, 800.0, 500.0];
        const ROOT: usize = usize::MAX;
        // 4,980 top-clamped, 10 visible, 10 bottom-clamped (normal DOM order).
        let frame_normal = |id: &usize| {
            Some(match *id {
                ROOT => scroller_frame,
                i if i < 4_980 => [10.0, 100.0, 600.0, 0.0],
                i if i < 4_990 => row(120.0 + 45.0 * (i - 4_980) as f64),
                _ => [10.0, 600.0, 600.0, 0.0],
            })
        };
        let children = |id: &usize| {
            if *id == ROOT {
                (0..5_000).collect()
            } else {
                Vec::new()
            }
        };

        for direction in ["up", "down"] {
            let reads = Cell::new(0);
            assert_eq!(
                clips_past_edge_in(
                    ROOT,
                    scroller_frame,
                    (300.0, 350.0),
                    direction,
                    &mut full_budget(),
                    &group_role,
                    &|id| {
                        reads.set(reads.get() + 1);
                        frame_normal(id)
                    },
                    &children,
                ),
                ClipKind::Clamped
            );
            assert_eq!(
                reads.get(),
                3,
                "{direction} should detect two clamped siblings in O(1) alternating probes"
            );
        }

        // Reversed DOM order (`flex-direction: column-reverse`): index 0 is at
        // the bottom, index 4,999 is at the top.
        let frame_reversed = |id: &usize| {
            Some(match *id {
                ROOT => scroller_frame,
                i if i < 10 => [10.0, 600.0, 600.0, 0.0],
                i if i < 20 => row(120.0 + 45.0 * (i - 10) as f64),
                _ => [10.0, 100.0, 600.0, 0.0],
            })
        };
        for direction in ["up", "down"] {
            let reads = Cell::new(0);
            assert_eq!(
                clips_past_edge_in(
                    ROOT,
                    scroller_frame,
                    (300.0, 350.0),
                    direction,
                    &mut full_budget(),
                    &group_role,
                    &|id| {
                        reads.set(reads.get() + 1);
                        frame_reversed(id)
                    },
                    &children,
                ),
                ClipKind::Clamped
            );
            assert_eq!(
                reads.get(),
                4,
                "{direction} in reversed DOM order should detect two clamped siblings in 4 probes"
            );
        }

        // Already at the bottom of a 5,000-row list: probe stops at MAX_CLIPS_CHECKS.
        let reads = Cell::new(0);
        let at_bottom = |id: &usize| {
            reads.set(reads.get() + 1);
            Some(if *id < 4_990 {
                [10.0, 100.0, 600.0, 0.0]
            } else {
                row(120.0 + 45.0 * (*id - 4_990) as f64)
            })
        };
        let mut budget = full_budget();
        assert_eq!(
            clips_past_edge_in(
                ROOT,
                scroller_frame,
                (300.0, 350.0),
                "down",
                &mut budget,
                &group_role,
                &at_bottom,
                &children,
            ),
            ClipKind::None
        );
        assert_eq!(reads.get(), MAX_CLIPS_CHECKS);

        // Tall partially visible last message touching y=600 in a 5,000-row
        // list: sibling scan leaves budget to descend into the last message.
        const LAST_CHILD_CLAMPED_1: usize = 9_999;
        const LAST_CHILD_CLAMPED_2: usize = 10_000;
        let tall_last_frame = |id: &usize| {
            Some(match *id {
                ROOT => scroller_frame,
                LAST_CHILD_CLAMPED_1 | LAST_CHILD_CLAMPED_2 => [10.0, 600.0, 600.0, 0.0],
                4_999 => [10.0, 420.0, 600.0, 180.0],
                i if i < 4_990 => [10.0, 100.0, 600.0, 0.0],
                i => row(120.0 + 30.0 * (i - 4_990) as f64),
            })
        };
        let tall_last_children = |id: &usize| match *id {
            ROOT => (0..5_000).collect(),
            4_999 => vec![LAST_CHILD_CLAMPED_1, LAST_CHILD_CLAMPED_2],
            _ => Vec::new(),
        };
        let reads = Cell::new(0);
        assert_eq!(
            clips_past_edge_in(
                ROOT,
                scroller_frame,
                (300.0, 200.0),
                "down",
                &mut full_budget(),
                &group_role,
                &|id| {
                    reads.set(reads.get() + 1);
                    tall_last_frame(id)
                },
                &tall_last_children,
            ),
            ClipKind::Clamped
        );
        assert!(reads.get() <= MAX_CLIPS_SIBLINGS_WITH_TOUCHING + 2);
    }

    #[test]
    fn collect_scroll_candidates_handles_nested_containers_and_skips_redundant_wrappers() {
        // Hierarchy:
        //   AXWindow -> NSView(AXGroup) -> RootScroll(AXScrollArea, same frame)
        //   -> OuterWeb(AXWebArea) -> ChatScroller(AXGroup, clips)
        //   -> IframeScroll(AXScrollArea, same frame) -> IframeWeb(AXWebArea)
        //   -> CodeScroll(AXScrollArea) -> Leaf(AXStaticText)
        const LEAF: usize = 0;
        const CODE_SCROLL: usize = 1;
        const IFRAME_WEB: usize = 2;
        const IFRAME_SCROLL: usize = 3;
        const CHAT_SCROLLER: usize = 4;
        const CHAT_CLAMPED_1: usize = 5;
        const CHAT_CLAMPED_2: usize = 11;
        const OUTER_WEB: usize = 6;
        const ROOT_SCROLL: usize = 7;
        const NS_VIEW: usize = 8;
        const WINDOW: usize = 9;
        const TITLEBAR_BTN: usize = 10;

        let role = |id: &usize| {
            Some(
                match *id {
                    LEAF => "AXStaticText",
                    CODE_SCROLL | IFRAME_SCROLL | ROOT_SCROLL => "AXScrollArea",
                    IFRAME_WEB | OUTER_WEB => "AXWebArea",
                    CHAT_SCROLLER | CHAT_CLAMPED_1 | CHAT_CLAMPED_2 | NS_VIEW => "AXGroup",
                    WINDOW => "AXWindow",
                    TITLEBAR_BTN => "AXButton",
                    _ => return None,
                }
                .to_owned(),
            )
        };
        let parent = |id: &usize| match *id {
            LEAF => Some(CODE_SCROLL),
            CODE_SCROLL => Some(IFRAME_WEB),
            IFRAME_WEB => Some(IFRAME_SCROLL),
            IFRAME_SCROLL => Some(CHAT_SCROLLER),
            CHAT_SCROLLER => Some(OUTER_WEB),
            OUTER_WEB => Some(ROOT_SCROLL),
            ROOT_SCROLL => Some(NS_VIEW),
            NS_VIEW | TITLEBAR_BTN => Some(WINDOW),
            _ => None,
        };
        let frame = |id: &usize| {
            Some(match *id {
                LEAF => [250.0, 260.0, 100.0, 20.0],
                CODE_SCROLL => [240.0, 240.0, 300.0, 100.0],
                IFRAME_WEB | IFRAME_SCROLL => [220.0, 200.0, 400.0, 200.0],
                CHAT_SCROLLER => [200.0, 100.0, 600.0, 500.0],
                CHAT_CLAMPED_1 | CHAT_CLAMPED_2 => [200.0, 600.0, 600.0, 0.0],
                OUTER_WEB | ROOT_SCROLL => [0.0, 40.0, 1200.0, 760.0],
                NS_VIEW => [0.0, 0.0, 1200.0, 800.0],
                TITLEBAR_BTN => [10.0, 10.0, 14.0, 14.0],
                _ => return None,
            })
        };
        let children = |id: &usize| match *id {
            CHAT_SCROLLER => vec![IFRAME_SCROLL, CHAT_CLAMPED_1, CHAT_CLAMPED_2],
            NS_VIEW => vec![ROOT_SCROLL],
            _ => Vec::new(),
        };

        let found = collect_scroll_candidates(
            LEAF,
            Some([0.0, 0.0, 1200.0, 800.0]),
            (300.0, 270.0),
            "down",
            &mut full_budget(),
            role,
            frame,
            frame,
            children,
            parent,
        );
        let ids: Vec<usize> = found.into_iter().map(|(id, _)| id).collect();
        assert_eq!(ids, vec![CODE_SCROLL, IFRAME_WEB, CHAT_SCROLLER, OUTER_WEB]);

        // Native titlebar button outside any AXWebArea/AXScrollArea returns
        // empty without reading any frames or children.
        let native = collect_scroll_candidates(
            TITLEBAR_BTN,
            Some([0.0, 0.0, 1200.0, 800.0]),
            (15.0, 15.0),
            "down",
            &mut full_budget(),
            role,
            |_| panic!("must not read rect without a scroll-role ancestor"),
            |_| panic!("must not read frame without a scroll-role ancestor"),
            |_| panic!("must not read children without a scroll-role ancestor"),
            parent,
        );
        assert!(native.is_empty());

        // Window clipping trims the container edge used for `past_edge`: a row
        // at y=520 is inside an unclipped 800 pt group, but past a 500 pt window.
        let clipped_found = collect_scroll_candidates(
            LEAF,
            Some([0.0, 0.0, 1200.0, 500.0]),
            (300.0, 270.0),
            "down",
            &mut full_budget(),
            |id| {
                Some(
                    match *id {
                        LEAF => "AXStaticText",
                        CHAT_SCROLLER => "AXGroup",
                        OUTER_WEB => "AXWebArea",
                        _ => return None,
                    }
                    .to_owned(),
                )
            },
            |id| {
                Some(match *id {
                    LEAF => [250.0, 260.0, 100.0, 20.0],
                    CHAT_SCROLLER => [200.0, 100.0, 600.0, 700.0],
                    OUTER_WEB => [0.0, 0.0, 1200.0, 800.0],
                    _ => return None,
                })
            },
            |id| {
                Some(match *id {
                    CHAT_CLAMPED_1 => [200.0, 520.0, 600.0, 40.0],
                    LEAF => [250.0, 260.0, 100.0, 20.0],
                    _ => return None,
                })
            },
            |id| {
                if *id == CHAT_SCROLLER {
                    vec![LEAF, CHAT_CLAMPED_1]
                } else {
                    Vec::new()
                }
            },
            |id| match *id {
                LEAF => Some(CHAT_SCROLLER),
                CHAT_SCROLLER => Some(OUTER_WEB),
                _ => None,
            },
        );
        assert_eq!(
            clipped_found
                .into_iter()
                .map(|(id, _)| id)
                .collect::<Vec<_>>(),
            vec![CHAT_SCROLLER, OUTER_WEB]
        );
    }

    #[test]
    fn search_gallops_past_scrolled_out_rows_and_stops_early_in_both_directions() {
        use std::cell::Cell;

        // 4,980 top-clamped, 10 visible, 10 bottom-clamped (single leaf each).
        let clamped_frame = |id: &usize| {
            Some(match *id {
                i if i < 4_980 => [10.0, 100.0, 600.0, 0.0],
                i if i < 4_990 => row(120.0 + 45.0 * (i - 4_980) as f64),
                _ => [10.0, 600.0, 600.0, 0.0],
            })
        };
        // With half-viewport 250 pt and pitch 45 pt, distance 260 pt targets
        // row 1 past the edge (4,990), and 300 pt targets row 2 (4,991).
        let down_reads = Cell::new(0);
        let down = search(
            || (0..5_000).collect(),
            VIEWPORT,
            "down",
            260.0,
            &mut full_budget(),
            |id| {
                down_reads.set(down_reads.get() + 1);
                clamped_frame(id)
            },
            |_| Vec::new(),
        )
        .unwrap();
        assert_eq!(down.nodes[down.clamped[0]].element, 4_990);
        assert!(
            down_reads.get() < 200,
            "down should gallop past 4,980 top-clamped rows, read {}",
            down_reads.get()
        );

        // Same efficiency for 4,980 unclipped (`behind`) rows above the viewport.
        let behind_reads = Cell::new(0);
        let behind_down = search(
            || (0..5_000).collect(),
            VIEWPORT,
            "down",
            300.0,
            &mut full_budget(),
            |id| {
                behind_reads.set(behind_reads.get() + 1);
                Some(match *id {
                    i if i < 4_980 => row(-5000.0 + i as f64),
                    i if i < 4_990 => row(120.0 + 45.0 * (i - 4_980) as f64),
                    i => row(620.0 + 50.0 * (i - 4_990) as f64),
                })
            },
            |_| Vec::new(),
        )
        .unwrap();
        assert!(!behind_down.beyond.is_empty());
        assert!(
            behind_reads.get() < 200,
            "down should gallop past 4,980 behind rows, read {}",
            behind_reads.get()
        );

        // Early stop when thousands of clamped rows sit in the scroll direction.
        for direction in ["down", "up"] {
            let reads = Cell::new(0);
            let found = search(
                || (0..5_000).collect(),
                VIEWPORT,
                direction,
                260.0,
                &mut full_budget(),
                |id| {
                    reads.set(reads.get() + 1);
                    Some(match *id {
                        i if i < 2_495 => [10.0, 100.0, 600.0, 0.0],
                        i if i < 2_505 => row(120.0 + 45.0 * (i - 2_495) as f64),
                        _ => [10.0, 600.0, 600.0, 0.0],
                    })
                },
                |_| Vec::new(),
            )
            .unwrap();
            let picked = found.nodes[found.clamped[0]].element;
            assert_eq!(picked, if direction == "down" { 2_505 } else { 2_494 });
            assert!(
                reads.get() < 250,
                "{direction} should stop early after buffering clamped leaves, read {}",
                reads.get()
            );
        }

        // Non-monotonic layout: an isolated target hidden inside a top-clamped
        // run that galloping skips is still found by pass 2 (`from_top = true`).
        let non_mono = search(
            || (0..40).collect(),
            VIEWPORT,
            "down",
            120.0,
            &mut full_budget(),
            |id| {
                Some(if *id == 10 {
                    row(700.0)
                } else {
                    [10.0, 100.0, 600.0, 0.0]
                })
            },
            |_| Vec::new(),
        )
        .unwrap();
        assert_eq!(non_mono.nodes[non_mono.beyond[0]].element, 10);
    }

    #[test]
    fn candidate_pickers_fall_back_for_partial_rows_dead_slivers_and_non_leaf_clamped_rows() {
        // Partially visible row followed by fully off-screen rows: partial is
        // first (matching `pick_reveal_target`), fully off-screen comes next.
        let rects = vec![row(580.0), row(590.0), row(640.0), row(700.0)];
        let beyond = pick_reveal_candidates(VIEWPORT, "down", 25.0, &rects);
        assert_eq!(beyond[0], 0);
        assert_eq!(beyond[1], 2);

        // When a clamped row's children all collapsed to 0x0 (only non-leaf
        // remains), `pick_clamped` stays leaf-only while `pick_clamped_candidates`
        // falls back to the non-leaf row in both directions.
        let non_leaf_down = vec![(row(200.0), true), ([10.0, 600.0, 600.0, 0.0], false)];
        assert_eq!(pick_clamped(VIEWPORT, "down", 300.0, &non_leaf_down), None);
        assert_eq!(
            pick_clamped_candidates(VIEWPORT, "down", 300.0, &non_leaf_down),
            vec![1]
        );
        let non_leaf_up = vec![
            ([10.0, 100.0, 600.0, 0.0], false),
            ([10.0, 100.0, 600.0, 0.0], false),
            (row(200.0), true),
        ];
        assert_eq!(
            pick_clamped_candidates(VIEWPORT, "up", 260.0, &non_leaf_up)[0],
            1
        );
        assert_eq!(
            pick_clamped_candidates(VIEWPORT, "up", 300.0, &non_leaf_up)[0],
            0
        );

        // Fallback jumps stay conservative (capped at +4, never leaping to +16
        // or the tail of the list on a throttled background renderer).
        let mut nodes: Vec<(Rect, bool)> = (0..6)
            .map(|i| (row(140.0 + 50.0 * i as f64), true))
            .collect();
        let first_clamped = nodes.len();
        for _ in 0..40 {
            nodes.push(([10.0, 600.0, 600.0, 0.0], true));
        }
        let candidates = pick_clamped_candidates(VIEWPORT, "down", 260.0, &nodes);
        assert_eq!(
            candidates,
            vec![
                first_clamped,
                first_clamped + 1,
                first_clamped + 2,
                first_clamped + 4,
            ]
        );
        assert!(candidates.iter().all(|&idx| idx <= first_clamped + 4));
        assert!(!candidates.contains(&(first_clamped + 39)));
    }

    #[test]
    fn references_prefer_interior_leaves_and_reveal_retries_only_on_no_op() {
        use std::cell::{Cell, RefCell};
        use std::rc::Rc;

        let make_node = |id: usize, rect: Rect| Node {
            element: id,
            rect,
            leaf: true,
        };
        // Node 0 is flush with the top edge (e.g. partially clipped header/row);
        // nodes 1, 2, 3 are interior; node 4 is flush with the bottom edge.
        let nodes = vec![
            make_node(0, [10.0, 100.0, 600.0, 30.0]),
            make_node(1, row(150.0)),
            make_node(2, row(300.0)),
            make_node(3, row(450.0)),
            make_node(4, [10.0, 570.0, 600.0, 30.0]),
            // Zero-height bottom sentinel (stays at y=600, h=0 even after scroll).
            make_node(5, [10.0, 600.0, 600.0, 0.0]),
            // Inert divider and real clamped row.
            make_node(6, [10.0, 600.0, 600.0, 1.0]),
            make_node(7, [10.0, 600.0, 600.0, 0.0]),
        ];
        assert_eq!(pick_references(VIEWPORT, "down", &nodes), vec![2, 1, 3]);
        assert_eq!(pick_references(VIEWPORT, "up", &nodes), vec![2, 1, 3]);

        // Sticky first reference (node 1) stays put while middle (node 2) and
        // bottom (node 3) scroll up by 120 pt for a zero-height sentinel target
        // (and vice versa for scrolling up).
        let down_effect = assess_reveal(
            "down",
            VIEWPORT,
            nodes[5].rect,
            Some(nodes[5].rect),
            &[
                (nodes[2].rect, Some(row(180.0))),
                (nodes[1].rect, Some(nodes[1].rect)),
                (nodes[3].rect, Some(row(330.0))),
            ],
        )
        .unwrap();
        assert!(down_effect.confirmed);
        assert_eq!(down_effect.distance, Some(120.0));

        let up_effect = assess_reveal(
            "up",
            VIEWPORT,
            [10.0, 100.0, 600.0, 0.0],
            None, // recycled virtualized target
            &[
                (nodes[1].rect, Some(nodes[1].rect)), // sticky header
                (nodes[2].rect, Some(row(390.0))),    // moved down by 90 pt
            ],
        )
        .unwrap();
        assert!(up_effect.confirmed);
        assert_eq!(up_effect.distance, Some(90.0));

        // Candidate 5 is unsupported (no sleep), candidate 6 is a no-op across
        // all polls, candidate 7 succeeds on the 2nd poll tick.
        let performed = RefCell::new(Vec::new());
        let sleeps = RefCell::new(Vec::new());
        let polls_on_7 = Cell::new(0);
        let effect = try_reveal_candidates(
            &nodes,
            &[5, 6, 7],
            &[2, 1, 3],
            "down",
            VIEWPORT,
            &mut full_budget(),
            |&id, _| {
                performed.borrow_mut().push(id);
                if id == 5 {
                    RevealAction::Unsupported
                } else {
                    RevealAction::Applied
                }
            },
            |&id, _| {
                if id == 7 {
                    let tick = polls_on_7.get() + 1;
                    polls_on_7.set(tick);
                    if tick >= 2 {
                        return Some(row(340.0));
                    }
                }
                Some(nodes[id].rect)
            },
            |d| sleeps.borrow_mut().push(d.as_millis() as u64),
        )
        .unwrap();
        assert!(effect.confirmed);
        assert_eq!(*performed.borrow(), vec![5, 6, 7]);
        assert_eq!(
            *sleeps.borrow(),
            vec![80, 120, 150, 200, 100, 150],
            "unsupported skips sleeping; no-op exhausts primary polls; fallback stops on tick 2"
        );

        // Recycled target (disappears without reference motion) is terminal:
        // candidate 7 is NOT attempted after candidate 6 changes the tree.
        let performed = RefCell::new(Vec::new());
        let ambiguous = try_reveal_candidates(
            &nodes,
            &[6, 7],
            &[2],
            "down",
            VIEWPORT,
            &mut full_budget(),
            |&id, _| {
                performed.borrow_mut().push(id);
                RevealAction::Applied
            },
            |&id, _| if id == 6 { None } else { Some(nodes[id].rect) },
            |_| {},
        )
        .unwrap();
        assert!(!ambiguous.confirmed);
        assert_eq!(*performed.borrow(), vec![6]);

        // After deadline expiry, the first candidate is still attempted once
        // within the tight grace cap, then remaining candidates, extra polls,
        // and reference reads are skipped.
        let now = Instant::now();
        let clock = Rc::new(Cell::new(now + SCROLL_BUDGET));
        let mut expired = SearchBudget::with_clock(10, now + SCROLL_BUDGET, clock);
        let performed = RefCell::new(Vec::new());
        let poll_count = Cell::new(0);
        let none = try_reveal_candidates(
            &nodes,
            &[6, 7],
            &[2],
            "down",
            VIEWPORT,
            &mut expired,
            |&id, _| {
                performed.borrow_mut().push(id);
                RevealAction::Applied
            },
            |&id, _| Some(nodes[id].rect),
            |_| poll_count.set(poll_count.get() + 1),
        );
        assert_eq!(none, None);
        assert_eq!(*performed.borrow(), vec![6]);
        assert_eq!(poll_count.get(), 1);
    }

    #[test]
    fn single_dividers_sentinels_and_chrome_roles_do_not_promote_wrapper() {
        const LEAF: usize = 0;
        const CARD: usize = 1;
        const DIVIDER_1PX: usize = 2;
        const SENTINEL_0PX: usize = 3;
        const HR_SPLITTER: usize = 4;
        const SCROLLBAR: usize = 5;
        const SCROLLER: usize = 6;
        const CLAMPED_1: usize = 7;
        const CLAMPED_2: usize = 8;
        const OUTER_WEB: usize = 9;
        const WRAPPER_1PX: usize = 10;

        let role = |id: &usize| {
            Some(
                match *id {
                    LEAF => "AXStaticText",
                    HR_SPLITTER => "AXSplitter",
                    SCROLLBAR => "AXScrollBar",
                    OUTER_WEB => "AXWebArea",
                    _ => "AXGroup",
                }
                .to_owned(),
            )
        };
        let parent = |id: &usize| match *id {
            LEAF => Some(CARD),
            CARD => Some(SCROLLER),
            SCROLLER => Some(OUTER_WEB),
            _ => None,
        };
        let frame = |id: &usize| {
            Some(match *id {
                LEAF => [220.0, 220.0, 560.0, 40.0],
                CARD => [200.0, 200.0, 600.0, 80.0],
                DIVIDER_1PX => [200.0, 279.0, 600.0, 1.0],
                WRAPPER_1PX => [200.0, 279.0, 600.0, 1.0],
                SENTINEL_0PX => [200.0, 280.0, 600.0, 0.0],
                HR_SPLITTER => [200.0, 279.0, 600.0, 1.0],
                SCROLLBAR => [792.0, 200.0, 8.0, 80.0],
                SCROLLER => [200.0, 100.0, 600.0, 500.0],
                CLAMPED_1 | CLAMPED_2 => [200.0, 600.0, 600.0, 0.0],
                OUTER_WEB => [0.0, 0.0, 1200.0, 800.0],
                _ => return None,
            })
        };

        for (label, card_children) in [
            ("single 1px divider", vec![LEAF, DIVIDER_1PX]),
            ("single 0px sentinel", vec![LEAF, SENTINEL_0PX]),
            (
                "hr splitter + 0px sentinel",
                vec![LEAF, HR_SPLITTER, SENTINEL_0PX],
            ),
            (
                "scrollbar + hr splitter",
                vec![LEAF, SCROLLBAR, HR_SPLITTER],
            ),
            ("nested single 1px divider wrapper", vec![LEAF, WRAPPER_1PX]),
        ] {
            let found = collect_scroll_candidates(
                LEAF,
                Some([0.0, 0.0, 1200.0, 800.0]),
                (400.0, 240.0),
                "down",
                &mut full_budget(),
                role,
                frame,
                frame,
                |id| match *id {
                    CARD => card_children.clone(),
                    WRAPPER_1PX => vec![DIVIDER_1PX],
                    SCROLLER => vec![CARD, CLAMPED_1, CLAMPED_2],
                    _ => Vec::new(),
                },
                parent,
            );
            let ids: Vec<usize> = found.into_iter().map(|(id, _)| id).collect();
            assert_eq!(
                ids,
                vec![SCROLLER, OUTER_WEB],
                "{label}: visible message card must not be promoted ahead of real scroller"
            );
        }
    }

    #[test]
    fn clipped_section_and_tall_message_do_not_shadow_enclosing_scroller() {
        const LEAF: usize = 0;
        const TALL_MSG: usize = 1;
        const SECTION: usize = 2;
        const SCROLLER: usize = 3;
        const SHELL: usize = 4;
        const SIDEBAR: usize = 5;
        const OUTER_WEB: usize = 6;
        const MSG_CLAMP_1: usize = 7;
        const MSG_CLAMP_2: usize = 8;
        const THREAD_CLAMP_1: usize = 9;
        const THREAD_CLAMP_2: usize = 10;
        const SIDEBAR_CLAMP_1: usize = 11;
        const SIDEBAR_CLAMP_2: usize = 12;
        const SIDEBAR_LEAF: usize = 13;

        let role = |id: &usize| {
            Some(
                match *id {
                    LEAF | SIDEBAR_LEAF => "AXStaticText",
                    OUTER_WEB => "AXWebArea",
                    _ => "AXGroup",
                }
                .to_owned(),
            )
        };
        let parent = |id: &usize| match *id {
            LEAF => Some(TALL_MSG),
            TALL_MSG => Some(SECTION),
            SECTION => Some(SCROLLER),
            SCROLLER | SIDEBAR => Some(SHELL),
            SIDEBAR_LEAF => Some(SIDEBAR),
            SHELL => Some(OUTER_WEB),
            _ => None,
        };
        let frame = |id: &usize| {
            Some(match *id {
                LEAF => [280.0, 480.0, 500.0, 40.0],
                // Partially clipped tall message and date section flush with
                // SCROLLER's bottom edge (y = 700).
                TALL_MSG => [270.0, 460.0, 520.0, 240.0],
                SECTION => [250.0, 420.0, 700.0, 280.0],
                SCROLLER => [250.0, 100.0, 700.0, 600.0],
                SIDEBAR => [0.0, 60.0, 250.0, 740.0],
                SIDEBAR_LEAF => [10.0, 200.0, 220.0, 30.0],
                SHELL => [0.0, 0.0, 1200.0, 800.0],
                OUTER_WEB => [0.0, 0.0, 1200.0, 800.0],
                MSG_CLAMP_1 | MSG_CLAMP_2 | THREAD_CLAMP_1 | THREAD_CLAMP_2 => {
                    [280.0, 700.0, 500.0, 0.0]
                }
                SIDEBAR_CLAMP_1 | SIDEBAR_CLAMP_2 => [10.0, 800.0, 220.0, 0.0],
                _ => return None,
            })
        };
        let children = |id: &usize| match *id {
            TALL_MSG => vec![LEAF, MSG_CLAMP_1, MSG_CLAMP_2],
            SECTION => vec![TALL_MSG],
            SCROLLER => vec![SECTION, THREAD_CLAMP_1, THREAD_CLAMP_2],
            SIDEBAR => vec![SIDEBAR_LEAF, SIDEBAR_CLAMP_1, SIDEBAR_CLAMP_2],
            SHELL => vec![SIDEBAR, SCROLLER],
            OUTER_WEB => vec![SHELL],
            _ => Vec::new(),
        };

        // Inside the clipped tall message / section, only SCROLLER and OUTER_WEB
        // remain so full-distance scrolls are not truncated by TALL_MSG or SECTION.
        let main_ids: Vec<usize> = collect_scroll_candidates(
            LEAF,
            Some([0.0, 0.0, 1200.0, 800.0]),
            (400.0, 500.0),
            "down",
            &mut full_budget(),
            role,
            frame,
            frame,
            children,
            parent,
        )
        .into_iter()
        .map(|(id, _)| id)
        .collect();
        assert_eq!(main_ids, vec![SCROLLER, OUTER_WEB]);

        // Inside the adjacent SIDEBAR (which shares bottom y = 800 with SHELL /
        // OUTER_WEB, beside SCROLLER as a disjoint sibling pane), SIDEBAR stays
        // promoted ahead of SHELL / OUTER_WEB.
        let sidebar_ids: Vec<usize> = collect_scroll_candidates(
            SIDEBAR_LEAF,
            Some([0.0, 0.0, 1200.0, 800.0]),
            (100.0, 210.0),
            "down",
            &mut full_budget(),
            role,
            frame,
            frame,
            children,
            parent,
        )
        .into_iter()
        .map(|(id, _)| id)
        .collect();
        assert_eq!(sidebar_ids.first().copied(), Some(SIDEBAR));
    }

    #[test]
    fn column_reverse_long_list_scrolls_up_and_down_to_adjacent_row() {
        // 5,000-row `flex-direction: column-reverse` chat list:
        // index 0 is newest (bottom), index 4,999 is oldest (top).
        for (below, above) in [(10usize, 4_980usize), (4_980usize, 10usize)] {
            let total = below + 10 + above;
            let frame = |id: &usize| {
                let i = *id;
                Some(if i < below {
                    [10.0, 600.0, 600.0, 0.0]
                } else if i < below + 10 {
                    // Index `below` is closest to the bottom; `below + 9` is
                    // closest to the top.
                    row(525.0 - 45.0 * (i - below) as f64)
                } else {
                    [10.0, 100.0, 600.0, 0.0]
                })
            };

            let up = search(
                || (0..total).collect(),
                VIEWPORT,
                "up",
                260.0,
                &mut full_budget(),
                frame,
                |_| Vec::new(),
            )
            .unwrap();
            let up_row = up.nodes[up.clamped[0]].element;
            assert_eq!(
                up_row,
                below + 10,
                "column-reverse up (below={below}, above={above}) must pick adjacent row {}, not far end 4999 (got {up_row})",
                below + 10
            );

            let down = search(
                || (0..total).collect(),
                VIEWPORT,
                "down",
                260.0,
                &mut full_budget(),
                frame,
                |_| Vec::new(),
            )
            .unwrap();
            let down_row = down.nodes[down.clamped[0]].element;
            assert_eq!(
                down_row,
                below - 1,
                "column-reverse down (below={below}, above={above}) must pick adjacent row {}, not far end 0 (got {down_row})",
                below - 1
            );
        }

        // Flush-edge HEADER and COMPOSER must not fool pass 1 into stopping
        // early inside a 5,000-row column-reverse list before reaching its rows.
        const REV_TOTAL: usize = 5_000;
        let frame_with_chrome = |id: &usize| {
            Some(match *id {
                HEADER => [0.0, 100.0, 800.0, 20.0],
                COMPOSER => [0.0, 570.0, 800.0, 30.0],
                LIST => VIEWPORT,
                id => {
                    let i = id - FIRST_ROW;
                    if i < 10 {
                        [10.0, 600.0, 600.0, 0.0]
                    } else if i < 19 {
                        row(520.0 - 45.0 * (i - 10) as f64)
                    } else {
                        [10.0, 100.0, 600.0, 0.0]
                    }
                }
            })
        };
        let up = search(
            || vec![HEADER, LIST, COMPOSER],
            VIEWPORT,
            "up",
            260.0,
            &mut full_budget(),
            frame_with_chrome,
            |id| {
                if *id == LIST {
                    (FIRST_ROW..FIRST_ROW + REV_TOTAL).collect()
                } else {
                    Vec::new()
                }
            },
        )
        .unwrap();
        assert_eq!(up.nodes[up.clamped[0]].element - FIRST_ROW, 19);
    }

    #[test]
    fn reveal_aborts_on_cannot_complete_and_truncates_reference_reads_at_expiry() {
        use std::cell::{Cell, RefCell};
        use std::rc::Rc;

        assert_eq!(
            classify_reveal_error(kAXErrorSuccess),
            RevealAction::Applied
        );
        assert_eq!(
            classify_reveal_error(kAXErrorActionUnsupported),
            RevealAction::Unsupported
        );
        assert_eq!(
            classify_reveal_error(kAXErrorInvalidUIElement),
            RevealAction::Unsupported
        );
        assert_eq!(
            classify_reveal_error(kAXErrorCannotComplete),
            RevealAction::Abort
        );
        assert_eq!(
            classify_reveal_error(kAXErrorAPIDisabled),
            RevealAction::Abort
        );

        let nodes = vec![
            Node {
                element: 0,
                rect: [10.0, 600.0, 600.0, 0.0],
                leaf: true,
            },
            Node {
                element: 1,
                rect: [10.0, 600.0, 600.0, 0.0],
                leaf: true,
            },
            Node {
                element: 2,
                rect: row(200.0),
                leaf: true,
            },
            Node {
                element: 3,
                rect: row(300.0),
                leaf: true,
            },
            Node {
                element: 4,
                rect: row(400.0),
                leaf: true,
            },
        ];

        // `kAXErrorCannotComplete` (`Abort`) stops immediately with zero sleeps,
        // zero frame reads, and no fallback candidate attempts.
        let performed = RefCell::new(Vec::new());
        let reads = Cell::new(0);
        let sleeps = Cell::new(0);
        let aborted = try_reveal_candidates(
            &nodes,
            &[0, 1],
            &[2, 3, 4],
            "down",
            VIEWPORT,
            &mut full_budget(),
            |&id, _| {
                performed.borrow_mut().push(id);
                classify_reveal_error(kAXErrorCannotComplete)
            },
            |_, _| {
                reads.set(reads.get() + 1);
                None
            },
            |_| sleeps.set(sleeps.get() + 1),
        );
        assert_eq!(aborted, None);
        assert_eq!(*performed.borrow(), vec![0]);
        assert_eq!(reads.get(), 0);
        assert_eq!(sleeps.get(), 0);

        // Expiring the budget during the first reference read truncates the
        // remaining reference reads and never dispatches fallback candidate 1.
        let start = Instant::now();
        let deadline = start + Duration::from_millis(200);
        let clock = Rc::new(Cell::new(start));
        let mut budget = SearchBudget::with_clock(100, deadline, Rc::clone(&clock));
        let read_ids = RefCell::new(Vec::new());
        let performed = RefCell::new(Vec::new());
        let none = try_reveal_candidates(
            &nodes,
            &[0, 1],
            &[2, 3, 4],
            "down",
            VIEWPORT,
            &mut budget,
            |&id, call_deadline| {
                assert!(call_deadline <= deadline + REVEAL_GRACE_BUDGET);
                performed.borrow_mut().push(id);
                RevealAction::Applied
            },
            |&id, call_deadline| {
                read_ids.borrow_mut().push(id);
                if id == 2 {
                    assert_eq!(call_deadline, deadline);
                    clock.set(deadline);
                }
                Some(nodes[id].rect)
            },
            |d| clock.set(clock.get() + d),
        );
        assert_eq!(none, None);
        assert_eq!(*performed.borrow(), vec![0]);
        assert_eq!(
            *read_ids.borrow(),
            vec![0, 2],
            "reference reads 3 and 4 must be skipped after budget expiry"
        );

        // Past the grace deadline, even the first candidate is skipped.
        let past_grace = Rc::new(Cell::new(deadline + REVEAL_GRACE_BUDGET));
        let mut expired = SearchBudget::with_clock(100, deadline, past_grace);
        let calls = Cell::new(0);
        let none = try_reveal_candidates(
            &nodes,
            &[0],
            &[2],
            "down",
            VIEWPORT,
            &mut expired,
            |_, _| {
                calls.set(calls.get() + 1);
                RevealAction::Applied
            },
            |_, _| panic!("must not read frames past grace deadline"),
            |_| panic!("must not sleep past grace deadline"),
        );
        assert_eq!(none, None);
        assert_eq!(calls.get(), 0);
    }

    #[test]
    fn gallop_probes_offset_zero_and_pass_two_recovers_missing_visible_rows() {
        // Items stored in reverse visit order: top (`offset = 0`) is element 0
        // (NOT skippable), followed by elements 1..5 (all skippable).
        let mut items: Vec<usize> = (0..6).rev().collect();
        let (jumped, cached, exhausted) = gallop_skippable(
            &mut items,
            &mut full_budget(),
            &|id| {
                Some(if *id == 0 {
                    row(300.0)
                } else {
                    [10.0, 100.0, 600.0, 0.0]
                })
            },
            &|rect| rect.is_some_and(|r| r[3] <= 1.5),
        );
        assert!(!jumped);
        assert!(!exhausted);
        assert_eq!(cached, Some(Some(row(300.0))));
        assert_eq!(
            items.last().copied(),
            Some(0),
            "offset = 0 must never be silently dropped unread"
        );

        // Non-monotonic virtualized DOM: a visible reference row and a closer
        // target sit at indices 5 and 6 inside a run of top-clamped rows that
        // pass 1 gallops over before hitting a distant target at index 39.
        // Because pass 1 skipped via galloping and saw zero `in_view` leaves,
        // pass 2 (`from_top = true`) must run and recover both.
        let found = search(
            || (0..40).collect(),
            VIEWPORT,
            "down",
            120.0,
            &mut full_budget(),
            |id| {
                Some(match *id {
                    5 => row(300.0),
                    6 => row(680.0),
                    39 => row(900.0),
                    _ => [10.0, 100.0, 600.0, 0.0],
                })
            },
            |_| Vec::new(),
        )
        .unwrap();
        assert_eq!(found.nodes[found.beyond[0]].element, 6);
        assert!(
            found
                .nodes
                .iter()
                .any(|n| n.element == 5 && in_view(VIEWPORT, n)),
            "pass 2 must recover the visible reference row skipped by galloping"
        );
    }

    #[test]
    fn assess_reveal_ignores_subpixel_and_cross_axis_jitter_and_stops_on_late_primary() {
        use std::cell::{Cell, RefCell};

        let target = [10.0, 600.0, 600.0, 0.0];
        let clock_ref = [500.0, 300.0, 48.0, 20.0];
        // Subpixel vertical jitter (<= 0.5 pt), pure cross-axis shift, and
        // width growth on a real-sized reference leaf must return `None` so
        // polling continues instead of aborting with `confirmed: false`.
        for jittered in [
            [500.0, 300.1, 48.0, 20.0],
            [500.0, 299.5, 48.0, 20.0],
            [508.0, 300.0, 48.0, 20.0],
            [500.0, 300.0, 62.0, 20.0],
        ] {
            assert_eq!(
                assess_reveal(
                    "down",
                    VIEWPORT,
                    target,
                    Some(target),
                    &[(clock_ref, Some(jittered))],
                ),
                None,
                "jitter {jittered:?} should be ignored"
            );
        }

        // If candidate 0 finishes moving after its initial poll ticks, just
        // before fallback candidate 1 is dispatched, do not dispatch candidate 1.
        let nodes = vec![
            Node {
                element: 0,
                rect: target,
                leaf: true,
            },
            Node {
                element: 1,
                rect: target,
                leaf: true,
            },
        ];
        let performed = RefCell::new(Vec::new());
        let reads_on_0 = Cell::new(0);
        let effect = try_reveal_candidates(
            &nodes,
            &[0, 1],
            &[],
            "down",
            VIEWPORT,
            &mut full_budget(),
            |&id, _| {
                performed.borrow_mut().push(id);
                RevealAction::Applied
            },
            |&id, _| {
                if id == 0 {
                    let n = reads_on_0.get() + 1;
                    reads_on_0.set(n);
                    if n > PRIMARY_REVEAL_POLL_DELAYS_MS.len() {
                        return Some(row(320.0));
                    }
                }
                Some(target)
            },
            |_| {},
        )
        .unwrap();
        assert!(effect.confirmed);
        assert_eq!(*performed.borrow(), vec![0]);
    }

    #[test]
    fn sibling_pane_exclusion_holds_with_over_32_children_and_iframe_group_is_kept() {
        // LOW-7: 50 children under SHELL; index 0 is a sibling-column SIDEBAR
        // with real `beyond` overflow, index 49 is a non-overflowing touching
        // wrapper overlapping `point`'s x (triggering the 32-sibling cap), and
        // index 25 is MAIN containing `point` on both axes. Because the level
        // was not fully scanned, SIDEBAR must not bypass sibling-pane exclusion.
        const SHELL: usize = usize::MAX;
        let group_role = |_: &usize| Some("AXGroup".to_owned());
        let shell_frame = [0.0, 40.0, 1200.0, 760.0];
        let frame_many = |id: &usize| {
            Some(match *id {
                SHELL => shell_frame,
                0 => [0.0, 40.0, 250.0, 900.0], // sibling column past bottom
                25 => [250.0, 40.0, 950.0, 760.0], // contains point (600, 400)
                49 => [250.0, 700.0, 950.0, 100.0], // primary touching bottom
                _ => [250.0, 60.0, 950.0, 20.0],
            })
        };
        assert_eq!(
            clips_past_edge_in(
                SHELL,
                shell_frame,
                (600.0, 400.0),
                "down",
                &mut full_budget(),
                &group_role,
                &frame_many,
                &|id| if *id == SHELL {
                    (0..50).collect()
                } else {
                    Vec::new()
                },
            ),
            ClipKind::None
        );

        // LOW-8: An `overflow: auto` AXGroup sharing the exact frame of a
        // full-viewport iframe's AXWebArea (with overflowing siblings) must be
        // kept, while the immediate same-frame AXScrollArea is skipped.
        const LEAF: usize = 0;
        const IFRAME_WEB: usize = 1;
        const IFRAME_SCROLL: usize = 2;
        const OVERFLOW_GROUP: usize = 3;
        const SIBLING_1: usize = 4;
        const SIBLING_2: usize = 5;
        const OUTER_WEB: usize = 6;
        let full = [0.0, 0.0, 1200.0, 800.0];
        let ids: Vec<usize> = collect_scroll_candidates(
            LEAF,
            Some(full),
            (600.0, 400.0),
            "down",
            &mut full_budget(),
            |id| {
                Some(
                    match *id {
                        LEAF => "AXStaticText",
                        IFRAME_WEB | OUTER_WEB => "AXWebArea",
                        IFRAME_SCROLL => "AXScrollArea",
                        OVERFLOW_GROUP | SIBLING_1 | SIBLING_2 => "AXGroup",
                        _ => return None,
                    }
                    .to_owned(),
                )
            },
            |id| {
                Some(match *id {
                    LEAF => [100.0, 100.0, 200.0, 20.0],
                    IFRAME_WEB | IFRAME_SCROLL | OVERFLOW_GROUP | OUTER_WEB => full,
                    SIBLING_1 | SIBLING_2 => [0.0, 800.0, 1200.0, 0.0],
                    _ => return None,
                })
            },
            |id| {
                Some(match *id {
                    LEAF => [100.0, 100.0, 200.0, 20.0],
                    IFRAME_WEB | IFRAME_SCROLL | OVERFLOW_GROUP | OUTER_WEB => full,
                    SIBLING_1 | SIBLING_2 => [0.0, 800.0, 1200.0, 0.0],
                    _ => return None,
                })
            },
            |id| match *id {
                OVERFLOW_GROUP => vec![IFRAME_SCROLL, SIBLING_1, SIBLING_2],
                OUTER_WEB => vec![OVERFLOW_GROUP],
                _ => Vec::new(),
            },
            |id| match *id {
                LEAF => Some(IFRAME_WEB),
                IFRAME_WEB => Some(IFRAME_SCROLL),
                IFRAME_SCROLL => Some(OVERFLOW_GROUP),
                OVERFLOW_GROUP => Some(OUTER_WEB),
                _ => None,
            },
        )
        .into_iter()
        .map(|(id, _)| id)
        .collect();
        assert_eq!(ids, vec![IFRAME_WEB, OVERFLOW_GROUP, OUTER_WEB]);

        // Also when OVERFLOW_GROUP wraps IFRAME_WEB directly (no AXScrollArea).
        let direct_ids: Vec<usize> = collect_scroll_candidates(
            LEAF,
            Some(full),
            (600.0, 400.0),
            "down",
            &mut full_budget(),
            |id| {
                Some(
                    match *id {
                        LEAF => "AXStaticText",
                        IFRAME_WEB | OUTER_WEB => "AXWebArea",
                        OVERFLOW_GROUP | SIBLING_1 | SIBLING_2 => "AXGroup",
                        _ => return None,
                    }
                    .to_owned(),
                )
            },
            |id| {
                Some(match *id {
                    LEAF => [100.0, 100.0, 200.0, 20.0],
                    IFRAME_WEB | OVERFLOW_GROUP | OUTER_WEB => full,
                    SIBLING_1 | SIBLING_2 => [0.0, 800.0, 1200.0, 0.0],
                    _ => return None,
                })
            },
            |id| {
                Some(match *id {
                    LEAF => [100.0, 100.0, 200.0, 20.0],
                    IFRAME_WEB | OVERFLOW_GROUP | OUTER_WEB => full,
                    SIBLING_1 | SIBLING_2 => [0.0, 800.0, 1200.0, 0.0],
                    _ => return None,
                })
            },
            |id| match *id {
                OVERFLOW_GROUP => vec![IFRAME_WEB, SIBLING_1, SIBLING_2],
                OUTER_WEB => vec![OVERFLOW_GROUP],
                _ => Vec::new(),
            },
            |id| match *id {
                LEAF => Some(IFRAME_WEB),
                IFRAME_WEB => Some(OVERFLOW_GROUP),
                OVERFLOW_GROUP => Some(OUTER_WEB),
                _ => None,
            },
        )
        .into_iter()
        .map(|(id, _)| id)
        .collect();
        assert_eq!(direct_ids, vec![IFRAME_WEB, OVERFLOW_GROUP, OUTER_WEB]);
    }
}
