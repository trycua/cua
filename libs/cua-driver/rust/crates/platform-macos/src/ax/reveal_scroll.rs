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

use core_foundation::base::{CFRelease, CFRetain, CFType, CFTypeRef, TCFType};

use super::bindings::{
    ax_get_window_id, copy_children, copy_element_attr, copy_string_attr, element_screen_frame,
    element_screen_rect, kAXErrorSuccess, perform_action, AXUIElementCopyElementAtPosition,
    AXUIElementCreateApplication, AXUIElementRef, AXUIElementSetMessagingTimeout,
};

/// Roles that scroll their content.
const CONTAINER_ROLES: &[&str] = &["AXScrollArea", "AXWebArea"];
/// Ancestors searched from the hit element for a scroll container.
const MAX_ASCENT: usize = 40;
/// Descendants visited when looking for the element to reveal.
const MAX_NODES: usize = 4_000;
/// Frames read across one scroll (candidate checks, all containers, and both
/// walk passes), with the scrolled-out rows passed over.
const MAX_FRAMES: usize = 40_000;
const MAX_DEPTH: usize = 80;
/// Shared wall-clock budget for one [`reveal_scroll`] search across hit-test,
/// candidate discovery, all candidate containers, and both walk passes.
const SCROLL_BUDGET: Duration = Duration::from_secs(3);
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
    let [vx, vy, vw, vh] = viewport;
    let mut best: Option<(usize, f64)> = None;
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
            _ => return None,
        };
        if !beyond || !fits {
            continue;
        }
        let gap = (edge - goal).abs();
        if best.is_none_or(|(_, best_gap)| gap < best_gap) {
            best = Some((index, gap));
        }
    }
    best.map(|(index, _)| index)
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
    let [vx, vy, vw, vh] = viewport;
    let vertical = matches!(direction, "up" | "down");
    let sliver = |r: &Rect| if vertical { r[3] <= 1.5 } else { r[2] <= 1.5 };
    let mut clamped: Vec<usize> = nodes
        .iter()
        .enumerate()
        .filter(|(_, (rect, leaf))| *leaf && clamped_past(viewport, direction, *rect))
        .map(|(index, _)| index)
        .collect();
    if clamped.is_empty() {
        return None;
    }
    if matches!(direction, "up" | "left") {
        clamped.reverse();
    }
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
    let rows = rows.min(clamped.len());
    Some(ClampedPick {
        index: clamped[rows - 1],
        rows,
        pitch,
    })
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

/// Result of one [`walk`] pass.
struct Walked<E> {
    nodes: Vec<Node<E>>,
    /// Whether at least one non-`behind` node was skipped solely because it was
    /// a repeated sliver clamped to another edge (only set when `!from_top`).
    skipped_repeated: bool,
}

/// The descendants under `roots` that can matter for a scroll in
/// `direction`, in document order.
///
/// The walk goes the way the scroll does, backward for up and left, and
/// passes over content already scrolled out on the other side. So the
/// budget goes to the visible content and then to what lies just past the
/// edge, however long the content is. With `from_top` it instead visits
/// everything from the start of the document until the budget runs out.
fn walk<E>(
    roots: Vec<E>,
    viewport: Rect,
    direction: &str,
    from_top: bool,
    budget: &mut SearchBudget,
    frame: impl Fn(&E) -> Option<Rect>,
    children: impl Fn(&E) -> Vec<E>,
) -> Walked<E> {
    enum Step<E> {
        Visit(E, usize),
        Keep(Node<E>),
    }
    let backward = !from_top && matches!(direction, "up" | "left");
    let out_of_the_way = |rect: Rect| {
        !clamped_past(viewport, direction, rect)
            && ["up", "down", "left", "right"]
                .iter()
                .any(|edge| clamped_past(viewport, edge, rect))
    };
    let push = |stack: &mut Vec<Step<E>>, mut siblings: Vec<E>, depth: usize| {
        if !backward {
            siblings.reverse();
        }
        stack.extend(siblings.into_iter().map(|next| Step::Visit(next, depth)));
    };
    let mut nodes = Vec::new();
    let mut stack = Vec::new();
    push(&mut stack, roots, 0);
    // Per depth, whether the sibling before was clamped to another edge.
    let mut passed = [false; MAX_DEPTH];
    let mut visited = 0usize;
    let mut skipped_repeated = false;
    let mut stopped = false;
    while let Some(step) = stack.pop() {
        let (element, depth) = match step {
            Step::Visit(element, depth)
                if !stopped && visited < MAX_NODES && budget.take_frame() =>
            {
                (element, depth)
            }
            Step::Visit(..) => {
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
        // Keep empty frames: Chromium's off-screen content is zero-height slivers.
        let rect = frame(&element);
        // Only a frame with size on both axes can rule out its subtree: a
        // zero-height wrapper (floats, absolutely positioned children) can
        // report a position the content does not have. Clamped siblings in a
        // row are most likely scrolled-out rows, so only the first is searched.
        let repeated = !from_top
            && rect.is_some_and(|rect| {
                let clamped = out_of_the_way(rect);
                std::mem::replace(&mut passed[depth], clamped) && clamped
            });
        let behind = rect.is_some_and(|[x, y, w, h]| {
            w > 0.0
                && h > 0.0
                && match direction {
                    "down" => y + h < viewport[1],
                    "up" => y > viewport[1] + viewport[3],
                    "right" => x + w < viewport[0],
                    "left" => x > viewport[0] + viewport[2],
                    _ => false,
                }
        });
        if behind {
            continue;
        }
        if repeated {
            skipped_repeated = true;
            continue;
        }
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
        // Backward, a parent comes after its children; the final reverse
        // puts both in document order.
        if backward {
            stack.extend(node.map(Step::Keep));
        } else {
            nodes.extend(node);
        }
        if let Some(first) = passed.get_mut(depth + 1) {
            *first = false;
        }
        push(&mut stack, below, depth + 1);
    }
    if backward {
        nodes.reverse();
    }
    Walked {
        nodes,
        skipped_repeated,
    }
}

/// What `search` found: the nodes, and the index of the row to reveal among
/// those with a real frame past the edge and among the clamped ones.
struct Found<E> {
    nodes: Vec<Node<E>>,
    beyond: Option<usize>,
    clamped: Option<usize>,
}

/// Find the row to reveal. A row that the first walk passes over by mistake
/// is left to a second one from the top.
fn search<E>(
    roots: impl Fn() -> Vec<E>,
    viewport: Rect,
    direction: &str,
    distance: f64,
    budget: &mut SearchBudget,
    frame: impl Fn(&E) -> Option<Rect>,
    children: impl Fn(&E) -> Vec<E>,
) -> Option<Found<E>> {
    for from_top in [false, true] {
        if budget.is_exhausted() {
            return None;
        }
        let Walked {
            nodes,
            skipped_repeated,
        } = walk(
            roots(),
            viewport,
            direction,
            from_top,
            budget,
            &frame,
            &children,
        );
        let rects: Vec<Rect> = nodes.iter().map(|node| node.rect).collect();
        let rows: Vec<(Rect, bool)> = nodes.iter().map(|node| (node.rect, node.leaf)).collect();
        let beyond = pick_reveal_target(viewport, direction, distance, &rects);
        let clamped = pick_clamped(viewport, direction, distance, &rows)
            .map(|pick| pick.index)
            // From the top, rows before the visible area count from the edge
            // only if the walk got as far as the visible area.
            .filter(|&index| {
                !from_top
                    || matches!(direction, "down" | "right")
                    || nodes[index..].iter().any(|node| in_view(viewport, node))
            });
        if beyond.is_some() || clamped.is_some() {
            return Some(Found {
                nodes,
                beyond,
                clamped,
            });
        }
        // A forward first pass that never skipped a repeated node visits the
        // exact same nodes as `from_top = true`, so a second pass is redundant.
        if !from_top && !matches!(direction, "up" | "left") && !skipped_repeated {
            return None;
        }
    }
    None
}

fn in_view<E>(viewport: Rect, node: &Node<E>) -> bool {
    node.leaf && real_size(node.rect) && contains(viewport, node.rect)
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
    let candidates = scroll_candidates(hit, direction, &mut budget);
    CFRelease(hit as CFTypeRef);
    let mut candidates = candidates.into_iter();
    while let Some((container, role)) = candidates.next() {
        let outcome = (!budget.is_exhausted())
            .then(|| reveal_in(container, &role, window, direction, distance, &mut budget))
            .flatten();
        CFRelease(container as CFTypeRef);
        if outcome.is_some() || budget.is_exhausted() {
            for (rest, _) in candidates {
                CFRelease(rest as CFTypeRef);
            }
            return outcome;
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

/// The elements at or above `element` to try, innermost first and retained:
/// each one that clips content past its edge in `direction`, then the
/// nearest scroll-role container. Empty without a scroll-role container.
unsafe fn scroll_candidates(
    element: AXUIElementRef,
    direction: &str,
    budget: &mut SearchBudget,
) -> Vec<(AXUIElementRef, String)> {
    let mut candidates = Vec::new();
    CFRetain(element as CFTypeRef);
    let mut current = element;
    for _ in 0..MAX_ASCENT {
        if budget.is_exhausted() {
            break;
        }
        set_messaging_timeout(current, budget.deadline);
        let role = copy_string_attr(current, "AXRole");
        match role.as_deref() {
            Some(role) if CONTAINER_ROLES.contains(&role) => {
                candidates.push((current, role.to_owned()));
                return candidates;
            }
            Some("AXWindow") | Some("AXApplication") | None => break,
            Some(role) => {
                if clips_past_edge(current, direction, budget) {
                    CFRetain(current as CFTypeRef);
                    candidates.push((current, role.to_owned()));
                }
            }
        }
        if budget.is_exhausted() {
            break;
        }
        set_messaging_timeout(current, budget.deadline);
        let Some(parent) = copy_element_attr(current, "AXParent") else {
            CFRelease(current as CFTypeRef);
            current = std::ptr::null_mut();
            break;
        };
        CFRelease(current as CFTypeRef);
        current = parent;
    }
    if !current.is_null() {
        CFRelease(current as CFTypeRef);
    }
    for (candidate, _) in candidates {
        CFRelease(candidate as CFTypeRef);
    }
    Vec::new()
}

/// Whether `element` holds content past its edge in `direction`: a direct
/// child lies beyond it, or is a sliver clamped to it.
unsafe fn clips_past_edge(
    element: AXUIElementRef,
    direction: &str,
    budget: &mut SearchBudget,
) -> bool {
    if !budget.take_frame() {
        return false;
    }
    set_messaging_timeout(element, budget.deadline);
    let Some(frame) = element_screen_rect(element).filter(|frame| real_size(*frame)) else {
        return false;
    };
    if budget.is_exhausted() {
        return false;
    }
    set_messaging_timeout(element, budget.deadline);
    let mut clips = false;
    for child in copy_children(element) {
        if !clips && budget.take_frame() {
            set_messaging_timeout(child, budget.deadline);
            clips = sliver_frame(child).is_some_and(|rect| past_edge(frame, direction, rect));
        }
        CFRelease(child as CFTypeRef);
    }
    clips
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
    let viewport = match window {
        Some(window) => intersect(frame, window)?,
        None => frame,
    };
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
    let reference = found.nodes.iter().find(|node| in_view(viewport, node));
    let mut revealed = false;
    let mut try_reveal = |index: usize| {
        if revealed && budget.is_expired() {
            return None;
        }
        revealed = true;
        let node = &found.nodes[index];
        // Give the single chosen reveal a full short timeout so a row found
        // right before the walk deadline does not fail spuriously at 10 ms.
        let _ = AXUIElementSetMessagingTimeout(ax(&node.element), AX_MESSAGING_TIMEOUT_SECONDS);
        perform_action(ax(&node.element), "AXScrollToVisible");
        std::thread::sleep(std::time::Duration::from_millis(150));
        assess_reveal(
            direction,
            viewport,
            node.rect,
            sliver_frame(ax(&node.element)),
            reference.map(|node| {
                let _ =
                    AXUIElementSetMessagingTimeout(ax(&node.element), AX_MESSAGING_TIMEOUT_SECONDS);
                (node.rect, sliver_frame(ax(&node.element)))
            }),
        )
    };
    // A partially visible row can already count as visible to Chromium.
    // Only try a clamped row when the first reveal had no observed effect.
    found
        .beyond
        .and_then(&mut try_reveal)
        .or_else(|| found.clamped.and_then(&mut try_reveal))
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
    reference: Option<(Rect, Option<Rect>)>,
) -> Option<RevealEffect> {
    let unknown = Some(RevealEffect {
        distance: None,
        confirmed: false,
    });
    let mut changed = false;
    let mut distance = None;
    for (start, end) in std::iter::once((before, after)).chain(reference) {
        if let Some(end) = end.filter(|r| real_size(start) && real_size(*r)) {
            let delta = displacement(direction, start, end);
            if delta < -0.5 {
                return unknown;
            }
            if delta > 0.5 {
                distance.get_or_insert(delta);
            }
        }
        changed |= end != Some(start);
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
            |after| assess_reveal("down", VIEWPORT, target, None, Some((sticky, after))).unwrap();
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
            Some((row(300.0), Some(row(350.0)))),
        )
        .unwrap();
        assert!(!effect.confirmed);
        assert_eq!(effect.distance, None);
    }

    #[test]
    fn clamped_target_only_reports_a_measured_distance() {
        let edge = [10.0, 600.0, 600.0, 0.0];
        assert_eq!(
            assess_reveal("down", VIEWPORT, edge, Some(edge), None),
            None
        );
        let shown = assess_reveal("down", VIEWPORT, edge, Some(row(350.0)), None).unwrap();
        assert!(shown.confirmed);
        assert_eq!(shown.distance, None);
        assert!(
            !assess_reveal("down", VIEWPORT, edge, None, None)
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
        let row = (found.nodes[found.clamped.unwrap()].element - FIRST_ROW) % rows;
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
        assert_eq!(found.nodes[found.beyond.unwrap()].rect, row(700.0));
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
            found.nodes[found.clamped.unwrap()].element % COLUMNS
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
}
