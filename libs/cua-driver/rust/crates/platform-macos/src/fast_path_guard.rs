// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! macOS side of the fast path (CUA-3102): record fingerprints and the
//! window image at read time, and read the live state at act time for the
//! shared checks in `cua_driver_core::fast_path`.
//!
//! With `fast_path` off (the default) every entry point returns at once and
//! nothing is recorded.

use crate::ax::bindings::{
    ancestry, copy_children, copy_element_attr, copy_string_attr, element_screen_rect,
    kAXErrorInvalidUIElement, read_attr, string_of, AXUIElementRef, Ax,
};
use crate::ax::tree::{title_element_text, title_or_title_element, AXNode};
use crate::windows::WindowCover;
use cua_driver_core::desktop_state::{desktop, Dispatch};
use cua_driver_core::fast_path::{
    self as fp,
    classify::{classify, HitInfo, TargetClass, TreeStats},
    fingerprint::{verify_element, Delivery, ElementFingerprint, ElementObservation, HitOutcome},
    pixel::GrayImage,
    pixel_guard::{self, CropSource, PixelGuardConfig},
    reason::{Reason, Verdict},
    store::{GuardStore, ReadImage, SnapshotFingerprints},
    window::{verify_window, PointerDelivery, WindowFingerprint, WindowObservation},
    wire, Rect,
};
use cua_driver_core::protocol::ToolResult;
use serde_json::Value;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Per-element AX messaging timeout for the act-time hit-test, so a hung
/// app cannot stall the check for the 6 s default.
const CHECK_TIMEOUT_S: f32 = 0.25;
const MAX_ANCESTORS: usize = 5;

fn label_of(title: Option<&str>, description: Option<&str>) -> Option<String> {
    let t = title.map(str::trim).filter(|s| !s.is_empty());
    let d = description.map(str::trim).filter(|s| !s.is_empty());
    t.or(d).map(str::to_owned)
}

// ── Read time ────────────────────────────────────────────────────────────

/// Fingerprints for the actionable rows of a published snapshot, in token
/// index order (the same filter `AxSnapshot::from_nodes` uses).
pub fn record_snapshot(
    store: &GuardStore,
    session: Option<&str>,
    pid: i32,
    window_id: u64,
    snapshot_id: u32,
    nodes: &[AXNode],
) {
    if !fp::mode().checks() {
        return;
    }
    let by_index: std::collections::HashMap<usize, &AXNode> = nodes
        .iter()
        .filter_map(|n| n.element_index.map(|i| (i, n)))
        .collect();
    let elements: Vec<ElementFingerprint> = nodes
        .iter()
        .filter(|n| n.element_index.is_some())
        .map(|n| ElementFingerprint {
            role: n.role.clone(),
            subrole: None,
            label: label_of(n.title.as_deref(), n.description.as_deref()),
            identifier: n.identifier.clone().filter(|s| !s.is_empty()),
            frame: n.frame.map(Rect::from_array),
            parent_index: n.parent_element_index,
            parent_label: n
                .parent_element_index
                .and_then(|p| by_index.get(&p))
                .and_then(|p| label_of(p.title.as_deref(), p.description.as_deref())),
        })
        .collect();
    let thin = nodes
        .iter()
        .filter(|n| n.frame.is_some_and(|f| f[3] <= 1.0))
        .count();
    store.put_snapshot(
        snapshot_id,
        SnapshotFingerprints {
            session: session.map(str::to_owned),
            pid,
            window_id,
            elements,
            element_count: nodes.len(),
            thin_frames: thin,
        },
    );
}

/// The read-time window image (greyscale, in memory) and the window
/// fingerprint for the pixel and window guards, for the caller to put in its
/// guard store.
pub fn read_image(
    pid: i32,
    window_id: u32,
    raw: &cua_driver_core::image_utils::CapturedImage,
    bounds: &crate::windows::WindowBounds,
) -> Option<ReadImage> {
    if !fp::mode().checks() {
        return None;
    }
    let image = wire::gray_from_captured(raw)?;
    let scale = if bounds.width > 0.0 {
        image.width as f64 / bounds.width
    } else {
        1.0
    };
    Some(ReadImage {
        snapshot_id: 0,
        image,
        window: WindowFingerprint {
            window_id: u64::from(window_id),
            pid,
            frame: Rect::new(bounds.x, bounds.y, bounds.width, bounds.height),
            scale,
        },
    })
}

/// Record only the window fingerprint (tree-only reads).
pub(crate) fn record_window(
    store: &GuardStore,
    session: Option<&str>,
    pid: i32,
    window: &crate::windows::WindowDescription,
) {
    if !fp::mode().checks() {
        return;
    }
    let window_id = u64::from(window.window_id);
    let scale = store
        .window(session, pid, window_id)
        .map(|w| w.scale)
        .unwrap_or(0.0);
    let b = &window.bounds;
    store.put_window(
        session,
        pid,
        WindowFingerprint {
            window_id,
            pid,
            frame: Rect::new(b.x, b.y, b.width, b.height),
            scale,
        },
    );
}

// ── Act time: live reads ─────────────────────────────────────────────────

/// Read role, label, identifier and frame from the live element.
///
/// # Safety
/// `element` must be a retained, live-or-dead `AXUIElementRef`.
unsafe fn observe(element: AXUIElementRef) -> ElementObservation {
    let role = match read_attr(element, "AXRole") {
        Err(error) if error == kAXErrorInvalidUIElement => return ElementObservation::default(),
        role => role.ok().flatten().as_ref().and_then(string_of),
    };
    let description = copy_string_attr(element, "AXDescription");
    let title = title_or_title_element(
        copy_string_attr(element, "AXTitle").as_deref(),
        description.as_deref(),
        || {
            title_element_text(
                copy_element_attr(element, "AXTitleUIElement")?,
                CHECK_TIMEOUT_S,
            )
        },
    );
    ElementObservation {
        valid: true,
        role,
        subrole: None,
        label: label_of(title.as_deref(), description.as_deref()),
        identifier: copy_string_attr(element, "AXIdentifier").filter(|s| !s.is_empty()),
        frame: element_screen_rect(element).map(Rect::from_array),
        parent_label: None,
    }
}

/// Hit-test `pid` at a screen point with a short timeout.
fn hit_test(pid: i32, x: f64, y: f64) -> Option<Ax> {
    Ax::app_within(pid, CHECK_TIMEOUT_S)?.at(x, y)
}

/// Whether `hit` is `target` or a descendant within a few ancestors.
pub(crate) unsafe fn is_self_or_ancestor(hit: AXUIElementRef, target: AXUIElementRef) -> bool {
    Ax::retain(target)
        .is_some_and(|target| ancestry(hit, MAX_ANCESTORS + 1).any(|element| element == target))
}

/// How many `AXParent` hops upward from an `AXLink` may match an enclosing text
/// element when `AXUIElementCopyElementAtPosition` collapses an inline SwiftUI
/// link hit onto its parent `AXStaticText` (or `AXTextArea`).
const MAX_LINK_TEXT_ANCESTORS: usize = 3;

fn is_link_text_container_role(role: &str) -> bool {
    matches!(role, "AXStaticText" | "AXTextArea")
}

/// Whether `hit` is a tightly bounded enclosing text container of `link`
/// without crossing any generic layout or clipping container (`AXGroup`,
/// `AXScrollArea`, `AXSheet`, `AXWindow`, `AXWebArea`, etc.).
fn is_enclosing_link_text<E: PartialEq>(
    hit: &E,
    link: &E,
    mut parent: impl FnMut(&E) -> Option<E>,
    mut role: impl FnMut(&E) -> Option<String>,
) -> bool {
    let mut next = parent(link);
    for _ in 0..MAX_LINK_TEXT_ANCESTORS {
        let Some(current) = next else {
            return false;
        };
        let Some(current_role) = role(&current) else {
            return false;
        };
        if !is_link_text_container_role(&current_role) {
            return false;
        }
        if &current == hit {
            return true;
        }
        next = parent(&current);
    }
    false
}

/// Whether `hit` is an enclosing `AXStaticText` (or `AXTextArea`) parent of
/// `link` within [`MAX_LINK_TEXT_ANCESTORS`] text-only hops.
///
/// For inline SwiftUI `AXLink` nodes, `AXUIElementCopyElementAtPosition` often
/// returns the enclosing `AXStaticText` instead of the `AXLink` child itself.
unsafe fn is_link_text_ancestor(hit: AXUIElementRef, link: AXUIElementRef) -> bool {
    let (Some(hit), Some(link)) = (Ax::retain(hit), Ax::retain(link)) else {
        return false;
    };
    is_enclosing_link_text(
        &hit,
        &link,
        |node| copy_element_attr(**node, "AXParent"),
        |node| copy_string_attr(**node, "AXRole"),
    )
}

fn hit_outcome_for_element(
    role: &str,
    self_or_ancestor: bool,
    enclosing_link_text: impl FnOnce() -> bool,
) -> HitOutcome {
    if self_or_ancestor || (role == "AXLink" && enclosing_link_text()) {
        HitOutcome::Target
    } else {
        HitOutcome::Other
    }
}

/// Whether `hit` or one of its ancestors matches the fingerprint's role and
/// label (pixel clicks carry no reference, only what was seen there).
unsafe fn matches_fingerprint(hit: AXUIElementRef, want: &ElementFingerprint) -> bool {
    ancestry(hit, MAX_ANCESTORS + 1).any(|element| {
        let now = observe(*element);
        now.role.as_deref() == Some(want.role.as_str()) && now.label == want.label
    })
}

unsafe fn hit_info(hit: AXUIElementRef) -> HitInfo {
    let o = observe(hit);
    HitInfo {
        is_window: o.role.as_deref() == Some("AXWindow"),
        role: o.role,
        has_label: o.label.is_some(),
        has_value: copy_string_attr(hit, "AXValue").is_some_and(|v| !v.trim().is_empty()),
        has_identifier: o.identifier.is_some(),
        frame: o.frame,
        child_count: Some(copy_children(hit).len()),
    }
}

/// The window as it is now, on any layer: menus and panels are read by
/// `get_window_state` too, so they must not count as gone here.
///
/// What covers the point is left out. Background delivery does not depend on
/// it, and foreground delivery raises the window first, so that is checked
/// after activation by [`ensure_uncovered`].
fn window_observation(window_id: u32, want: &WindowFingerprint) -> WindowObservation {
    window_observation_with(
        crate::windows::describe_window(window_id),
        want,
        crate::windows::on_current_space_for_description,
    )
}

fn window_observation_with(
    info: Option<crate::windows::WindowDescription>,
    want: &WindowFingerprint,
    on_current_space: impl FnOnce(&crate::windows::WindowDescription) -> Option<bool>,
) -> WindowObservation {
    let Some(info) = info else {
        return WindowObservation {
            exists: false,
            pid: want.pid,
            frame: want.frame,
            scale: want.scale,
            visible: false,
            pid_at_point: None,
            covered_at_point: None,
        };
    };
    let b = &info.bounds;
    let visible = info.is_on_screen && on_current_space(&info) != Some(false);
    WindowObservation {
        exists: true,
        pid: info.pid,
        frame: Rect::new(b.x, b.y, b.width, b.height),
        // A scale change shows as a size change in pixels; points are enough.
        scale: want.scale,
        visible,
        pid_at_point: None,
        covered_at_point: None,
    }
}

/// How long a raise may take to show in WindowServer's window order.
const RAISE_SETTLE: Duration = Duration::from_millis(250);
const RAISE_POLL: Duration = Duration::from_millis(15);

/// A foreground click withheld because the target window could not be confirmed
/// uncovered at the point after activation.
#[derive(Debug)]
pub(crate) struct Occluded {
    pid: i32,
    window_id: u32,
    detail: &'static str,
    check_ms: f64,
}

#[cfg(test)]
impl Occluded {
    pub(crate) fn for_test(pid: i32, window_id: u32, detail: &'static str, check_ms: f64) -> Self {
        Self {
            pid,
            window_id,
            detail,
            check_ms,
        }
    }
}

impl std::fmt::Display for Occluded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.detail)
    }
}

impl std::error::Error for Occluded {}

/// Check, once foreground activation has raised `window_id`, that it is on
/// screen, contains `screen`, and no other interactive window covers the point
/// the global event is about to hit.
///
/// Returns `Ok(Some(summary))` in `shadow` mode when the check would have
/// refused, `Ok(None)` when uncovered or when checks are off, and `Err(Occluded)`
/// when enforcing and the target stayed blocked past [`RAISE_SETTLE`].
pub(crate) fn ensure_uncovered(
    pid: i32,
    window_id: u32,
    screen: (f64, f64),
) -> anyhow::Result<Option<Value>> {
    let mode = fp::mode();
    let dispatch = Dispatch::current();
    let deadline = dispatch.limit(Instant::now() + RAISE_SETTLE);
    ensure_uncovered_with(
        mode,
        pid,
        window_id,
        deadline,
        RAISE_POLL,
        || dispatch.check(),
        || crate::windows::window_covering(window_id, screen.0, screen.1),
        |until| {
            let epoch = desktop().snapshot().epoch;
            desktop().until(until, |s| (s.epoch != epoch).then_some(()));
        },
    )
}

#[allow(clippy::too_many_arguments)]
fn ensure_uncovered_with(
    mode: fp::FastPathMode,
    pid: i32,
    window_id: u32,
    deadline: Instant,
    poll: Duration,
    mut check_cancel: impl FnMut() -> anyhow::Result<()>,
    mut probe: impl FnMut() -> WindowCover,
    mut wait_until: impl FnMut(Instant),
) -> anyhow::Result<Option<Value>> {
    if !mode.checks() {
        return Ok(None);
    }
    let started = Instant::now();
    let cover = loop {
        check_cancel()?;
        match probe() {
            WindowCover::Uncovered => return Ok(None),
            blocked => {
                check_cancel()?;
                let now = Instant::now();
                if now >= deadline {
                    break blocked;
                }
                wait_until(deadline.min(now + poll));
            }
        }
    };
    let (cover_window_id, detail) = match cover {
        WindowCover::Uncovered => return Ok(None),
        WindowCover::Covered(cover) if cover.pid == pid => {
            (Some(cover.window_id), "another window covers the point")
        }
        WindowCover::Covered(cover) => (
            Some(cover.window_id),
            "another app's window is at the point",
        ),
        WindowCover::TargetMissing => (None, "target window is no longer on screen"),
        WindowCover::PointOutsideTarget => (None, "point is outside the target window"),
    };
    let check_ms = started.elapsed().as_secs_f64() * 1000.0;
    tracing::debug!(
        target: "cua_driver::fast_path",
        window_id,
        cover = ?cover_window_id,
        check_ms,
        detail,
        "fast-path occlusion check"
    );
    if !mode.enforces() {
        return Ok(Some(wire::check_summary(
            &Verdict::refuse(Reason::Occluded, detail),
            None,
            "window",
            check_ms,
        )));
    }
    Err(anyhow::Error::new(Occluded {
        pid,
        window_id,
        detail,
        check_ms,
    }))
}

/// The refusal for an [`Occluded`] delivery error; `None` for any other.
pub(crate) fn occluded_result(tool: &str, error: &anyhow::Error) -> Option<ToolResult> {
    let occluded = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<Occluded>())?;
    Some(wire::refusal(
        tool,
        Reason::Occluded,
        occluded.detail,
        None,
        occluded.pid,
        Some(u64::from(occluded.window_id)),
        occluded.check_ms,
    ))
}

/// Act-time crops from the window itself (never the screen).
struct WindowCrops {
    window_id: u32,
    /// Expected image size; a capture of another size means the window
    /// changed under us.
    size: (usize, usize),
}

impl CropSource for WindowCrops {
    fn capture(&mut self, x: i64, y: i64, w: usize, h: usize) -> Option<GrayImage> {
        let raw = crate::capture::screenshot_window_image(self.window_id).ok()?;
        let full = wire::gray_from_captured(&raw)?;
        if (full.width, full.height) != self.size {
            return None;
        }
        full.crop(x, y, w, h)
    }
    fn sleep_ms(&mut self, ms: u64) {
        std::thread::sleep(std::time::Duration::from_millis(ms));
    }
}

// ── Act time: guards ─────────────────────────────────────────────────────

/// What the caller does after a guard.
pub enum Outcome {
    /// Act. `summary` goes into the result under `fast_path`; `relocate` is
    /// a point offset in screen points for a proven pure move.
    Proceed {
        summary: Option<Value>,
        relocate: Option<(f64, f64)>,
    },
    Refuse(ToolResult),
}

#[allow(clippy::too_many_arguments)]
fn finish(
    tool: &str,
    verdict: Verdict,
    class: Option<TargetClass>,
    verified: &str,
    pid: i32,
    window_id: Option<u64>,
    started: Instant,
    relocate_scale: f64,
) -> Outcome {
    let ms = started.elapsed().as_secs_f64() * 1000.0;
    let enforce = fp::mode().enforces();
    tracing::debug!(
        target: "cua_driver::fast_path",
        tool, verified, check_ms = ms, verdict = ?verdict, "fast-path check"
    );
    match &verdict {
        Verdict::Refuse { reason, detail } if enforce => Outcome::Refuse(wire::refusal(
            tool, *reason, detail, class, pid, window_id, ms,
        )),
        Verdict::Relocated { dx, dy } if enforce => Outcome::Proceed {
            summary: Some(wire::check_summary(&verdict, class, verified, ms)),
            relocate: Some((dx / relocate_scale, dy / relocate_scale)),
        },
        _ => Outcome::Proceed {
            summary: Some(wire::check_summary(&verdict, class, verified, ms)),
            relocate: None,
        },
    }
}

/// The token path: check the cached element against its fingerprint.
/// `pixel` is true when the action is delivered as a pointer event at the
/// element's centre (middle click, multiple clicks or a pixel-routed AXLink).
pub(crate) fn guard_element(
    store: &GuardStore,
    pid: i32,
    window_id: u32,
    (snapshot_id, index): (u32, usize),
    element_ptr: usize,
    target: &crate::ax::snapshot::ClickTarget<'_>,
    pixel: bool,
) -> Outcome {
    if !fp::mode().checks() {
        return Outcome::Proceed {
            summary: None,
            relocate: None,
        };
    }
    let started = Instant::now();
    let Some((_, _, want)) = store.element(snapshot_id, index) else {
        // Read before the flag was on: nothing to compare.
        return Outcome::Proceed {
            summary: Some(wire::check_summary(&Verdict::Ok, None, "none", 0.0)),
            relocate: None,
        };
    };
    let verdict = unsafe {
        let identity = target.identity;
        let element = element_ptr as AXUIElementRef;
        let now = ElementObservation {
            valid: true,
            role: Some(identity.role.clone()),
            label: label_of(identity.title.as_deref(), identity.description.as_deref()),
            identifier: identity.identifier.clone().filter(|s| !s.is_empty()),
            frame: target.frame.map(Rect::from_array),
            ..Default::default()
        };
        let delivery = if pixel {
            Delivery::Pixel
        } else {
            Delivery::Semantic
        };
        let hit = if pixel {
            now.frame.map(|f| {
                let (cx, cy) = f.center();
                match hit_test(pid, cx, cy) {
                    Some(h) => hit_outcome_for_element(
                        &identity.role,
                        is_self_or_ancestor(*h, element),
                        || is_link_text_ancestor(*h, element),
                    ),
                    None => HitOutcome::Nothing,
                }
            })
        } else {
            None
        };
        let mut verdict = verify_element(&want, &now, delivery, hit);
        // Pixel delivery recomputes the point from the live frame anyway, so
        // a proven pure move is fine once the new point hits the element.
        if let Verdict::Relocated { .. } = verdict {
            if hit == Some(HitOutcome::Target) {
                verdict = Verdict::Ok;
            } else {
                verdict = Verdict::refuse(
                    Reason::Moved,
                    "the element moved and is covered at its new spot",
                );
            }
        }
        verdict
    };
    finish(
        "click",
        verdict,
        Some(TargetClass::Rich),
        "ax",
        pid,
        Some(u64::from(window_id)),
        started,
        1.0,
    )
}

/// The pixel path: window guards for every click, then the AX check where
/// the tree saw an element at the point, or the pixel check where it did
/// not (sparse, no tree, remote surfaces).
#[allow(clippy::too_many_arguments)]
pub async fn guard_pixel(
    store: Arc<GuardStore>,
    session: Option<String>,
    tool: &str,
    pid: i32,
    window_id: u32,
    local: (f64, f64),
    screen: (f64, f64),
    foreground: bool,
) -> Outcome {
    if !fp::mode().checks() {
        return Outcome::Proceed {
            summary: None,
            relocate: None,
        };
    }
    let started = Instant::now();
    let wid = u64::from(window_id);
    let tool_name = tool.to_owned();
    let (verdict, class, verified, scale) = tokio::task::spawn_blocking(move || unsafe {
        let session = session.as_deref();
        let image = store.image(session, pid, wid);
        let window_fp = image
            .as_ref()
            .map(|i| i.window)
            .or_else(|| store.window(session, pid, wid));
        let delivery = if foreground {
            PointerDelivery::Screen
        } else {
            PointerDelivery::Background
        };
        if let Some(want) = window_fp.as_ref() {
            let now = window_observation(window_id, want);
            let v = verify_window(want, &now, delivery);
            if !v.is_ok() {
                return (v, None, "window", 1.0);
            }
        }
        let hit = hit_test(pid, screen.0, screen.1);
        let info = hit.as_ref().map(|h| hit_info(**h));
        let window_rect = window_fp
            .map(|w| w.frame)
            .unwrap_or(Rect::new(0.0, 0.0, 0.0, 0.0));
        let stats = store
            .latest_stats(session, pid, wid)
            .map(|(elements, thin_frames)| TreeStats {
                elements,
                thin_frames,
            });
        let class = classify(info.as_ref(), stats.as_ref(), window_rect);
        let seen = store.element_at(session, pid, wid, screen.0, screen.1);

        // Rich target the agent saw in the tree: the element there now must
        // be the one it saw (or contain the hit).
        if class == TargetClass::Rich {
            if let (Some(want), Some(h)) = (seen.as_ref(), hit.as_ref()) {
                let v = if matches_fingerprint(**h, want) {
                    Verdict::Ok
                } else {
                    Verdict::refuse(
                        Reason::HitMismatch,
                        format!(
                            "you saw {} {:?} at this point; something else is there now",
                            want.role,
                            want.label.clone().unwrap_or_default()
                        ),
                    )
                };
                return (v, Some(class), "ax", 1.0);
            }
        }
        // Sparse, remote, or a rich point the tree never listed: pixels.
        let Some(read) = image else {
            return (Verdict::Ok, Some(class), "window_only", 1.0);
        };
        let scale = read.window.scale.max(1.0);
        let point = (local.0 * scale, local.1 * scale);
        let cfg = PixelGuardConfig::for_scale(scale, class == TargetClass::Remote);
        let mut src = WindowCrops {
            window_id,
            size: (read.image.width, read.image.height),
        };
        let check = pixel_guard::check(&read.image, point, &cfg, &mut src);
        (check.verdict, Some(class), "pixels", scale)
    })
    .await
    .unwrap_or((Verdict::Ok, None, "none", 1.0));
    finish(
        &tool_name,
        verdict,
        class,
        verified,
        pid,
        Some(wid),
        started,
        scale,
    )
}

/// Attach a check summary to a result.
pub fn annotate(result: &mut ToolResult, summary: Option<Value>) {
    if let Some(summary) = summary {
        wire::annotate(result, summary);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn label_prefers_title_then_description() {
        assert_eq!(label_of(Some(" Save "), Some("x")).as_deref(), Some("Save"));
        assert_eq!(label_of(Some(""), Some("2")).as_deref(), Some("2"));
        assert_eq!(label_of(None, Some("  ")), None);
    }

    #[test]
    fn an_occluded_delivery_keeps_the_guard_refusal_through_context() {
        let error = anyhow::Error::new(Occluded {
            pid: 42,
            window_id: 7,
            detail: "another window covers the point",
            check_ms: 1.0,
        })
        .context("foreground click failed")
        .context("delivery wrapper");
        let refusal = occluded_result("click", &error).expect("typed error in chain");
        let structured = refusal.structured_content.expect("structured refusal");
        assert_eq!(structured["reason"], "occluded");
        assert_eq!(structured["effect"], "refused");
        assert_eq!(structured["next_call"]["args"]["window_id"], 7);
        assert!(occluded_result("click", &anyhow::anyhow!("other")).is_none());
    }

    #[test]
    fn ensure_uncovered_fails_closed_for_missing_outside_and_covered_targets() {
        let other = crate::windows::WindowDescription {
            window_id: 9,
            pid: 99,
            app_name: "Other".into(),
            title: String::new(),
            bounds: crate::windows::WindowBounds {
                x: 0.0,
                y: 0.0,
                width: 100.0,
                height: 100.0,
            },
            layer: 8,
            is_on_screen: true,
            alpha: 1.0,
        };
        let same = crate::windows::WindowDescription {
            pid: 42,
            ..other.clone()
        };
        for (cover, expected_detail) in [
            (
                WindowCover::TargetMissing,
                "target window is no longer on screen",
            ),
            (
                WindowCover::PointOutsideTarget,
                "point is outside the target window",
            ),
            (
                WindowCover::Covered(same),
                "another window covers the point",
            ),
            (
                WindowCover::Covered(other),
                "another app's window is at the point",
            ),
        ] {
            let err = ensure_uncovered_with(
                fp::FastPathMode::Guard,
                42,
                7,
                Instant::now(),
                Duration::from_millis(1),
                || Ok(()),
                || cover.clone(),
                |_| panic!("must not wait after deadline"),
            )
            .expect_err("must fail closed");
            let refusal = occluded_result("click", &err).expect("occluded error");
            let structured = refusal.structured_content.expect("structured refusal");
            assert_eq!(structured["reason"], "occluded");
            assert_eq!(structured["detail"], expected_detail);
        }
    }

    #[test]
    fn ensure_uncovered_retries_all_blocked_states_and_reports_shadow_verdict() {
        let cover = crate::windows::WindowDescription {
            window_id: 9,
            pid: 99,
            app_name: "Other".into(),
            title: String::new(),
            bounds: crate::windows::WindowBounds {
                x: 0.0,
                y: 0.0,
                width: 100.0,
                height: 100.0,
            },
            layer: 0,
            is_on_screen: true,
            alpha: 1.0,
        };
        let mut states = [
            WindowCover::Covered(cover),
            WindowCover::TargetMissing,
            WindowCover::PointOutsideTarget,
            WindowCover::Uncovered,
        ]
        .into_iter();
        let mut waits = 0;
        let outcome = ensure_uncovered_with(
            fp::FastPathMode::Guard,
            42,
            7,
            Instant::now() + Duration::from_secs(1),
            Duration::from_millis(1),
            || Ok(()),
            || states.next().unwrap_or(WindowCover::Uncovered),
            |_| waits += 1,
        )
        .expect("should succeed once window settles");
        assert_eq!(outcome, None);
        assert_eq!(waits, 3);

        // Shadow mode succeeds while carrying `would_refuse` and `detail`.
        let shadow = ensure_uncovered_with(
            fp::FastPathMode::Shadow,
            42,
            7,
            Instant::now(),
            Duration::from_millis(1),
            || Ok(()),
            || WindowCover::TargetMissing,
            |_| {},
        )
        .expect("shadow mode does not refuse")
        .expect("shadow summary");
        assert_eq!(shadow["would_refuse"], "occluded");
        assert_eq!(shadow["detail"], "target window is no longer on screen");

        // Off mode returns immediately without probing or checking cancellation.
        let off = ensure_uncovered_with(
            fp::FastPathMode::Off,
            42,
            7,
            Instant::now(),
            Duration::from_millis(1),
            || panic!("off mode skips cancellation check"),
            || panic!("off mode skips probe"),
            |_| panic!("off mode skips wait"),
        )
        .expect("off mode succeeds");
        assert_eq!(off, None);
    }

    #[test]
    fn ensure_uncovered_stops_immediately_when_cancelled() {
        let mut checks = 0;
        let mut waits = 0;
        let err = ensure_uncovered_with(
            fp::FastPathMode::Guard,
            42,
            7,
            Instant::now() + Duration::from_secs(5),
            Duration::from_millis(15),
            || {
                checks += 1;
                if checks >= 2 {
                    anyhow::bail!("input interrupted: request ended");
                }
                Ok(())
            },
            || WindowCover::TargetMissing,
            |_| waits += 1,
        )
        .expect_err("cancelled dispatch returns error");
        assert!(occluded_result("click", &err).is_none());
        assert!(err.to_string().contains("input interrupted"));
        assert_eq!(waits, 0);
    }

    #[test]
    fn axlink_hit_accepts_bounded_enclosing_text_parent_only() {
        #[derive(Clone, Copy)]
        struct Node {
            parent: Option<usize>,
            role: Option<&'static str>,
        }
        // 0: AXWindow
        // 1: AXGroup (parent 0)
        // 2: AXScrollArea (parent 1)
        // 3: AXStaticText (parent 2)
        // 4: AXLink (parent 3)
        // 5: sibling AXStaticText (parent 2)
        // 6: AXTextArea (parent 2)
        // 7: AXLink (parent 6)
        // 8: AXStaticText (parent 3) -- hop 2
        // 9: AXStaticText (parent 8) -- hop 1
        // 10: AXLink (parent 9)
        // 11: AXStaticText (parent 9)
        // 12: AXLink (parent 11) -- node 3 is 4 hops away (> MAX_LINK_TEXT_ANCESTORS)
        // 13: AXStaticText (parent 0)
        // 14: AXGroup (parent 13)
        // 15: AXLink (parent 14) -- separated from AXStaticText by AXGroup
        // 16: AXSheet (parent 0)
        // 17: AXLink (parent 16)
        // 18: None role (parent 3)
        // 19: AXLink (parent 18)
        let tree = [
            Node {
                parent: None,
                role: Some("AXWindow"),
            },
            Node {
                parent: Some(0),
                role: Some("AXGroup"),
            },
            Node {
                parent: Some(1),
                role: Some("AXScrollArea"),
            },
            Node {
                parent: Some(2),
                role: Some("AXStaticText"),
            },
            Node {
                parent: Some(3),
                role: Some("AXLink"),
            },
            Node {
                parent: Some(2),
                role: Some("AXStaticText"),
            },
            Node {
                parent: Some(2),
                role: Some("AXTextArea"),
            },
            Node {
                parent: Some(6),
                role: Some("AXLink"),
            },
            Node {
                parent: Some(3),
                role: Some("AXStaticText"),
            },
            Node {
                parent: Some(8),
                role: Some("AXStaticText"),
            },
            Node {
                parent: Some(9),
                role: Some("AXLink"),
            },
            Node {
                parent: Some(9),
                role: Some("AXStaticText"),
            },
            Node {
                parent: Some(11),
                role: Some("AXLink"),
            },
            Node {
                parent: Some(0),
                role: Some("AXStaticText"),
            },
            Node {
                parent: Some(13),
                role: Some("AXGroup"),
            },
            Node {
                parent: Some(14),
                role: Some("AXLink"),
            },
            Node {
                parent: Some(0),
                role: Some("AXSheet"),
            },
            Node {
                parent: Some(16),
                role: Some("AXLink"),
            },
            Node {
                parent: Some(3),
                role: None,
            },
            Node {
                parent: Some(18),
                role: Some("AXLink"),
            },
        ];
        let matches = |hit: usize, link: usize| {
            is_enclosing_link_text(
                &hit,
                &link,
                |&id| tree[id].parent,
                |&id| tree[id].role.map(str::to_owned),
            )
        };

        // Direct AXStaticText and AXTextArea parents match.
        assert!(matches(3, 4));
        assert!(matches(6, 7));
        // Nested text up to MAX_LINK_TEXT_ANCESTORS (3 hops) matches; 4 hops fails.
        assert!(matches(3, 10));
        assert!(!matches(3, 12));
        // Sibling static text and unrelated nodes fail.
        assert!(!matches(5, 4));
        // Generic containers never match, even when direct or enclosing.
        for container in [0, 1, 2] {
            assert!(!matches(container, 4), "container {container}");
        }
        assert!(!matches(16, 17));
        assert!(!matches(14, 15));
        // Walk stops at generic containers and unreadable roles.
        assert!(!matches(13, 15));
        assert!(!matches(3, 19));

        // Only AXLink consults the enclosing-text fallback; self-or-ancestor skips it.
        assert_eq!(
            hit_outcome_for_element("AXLink", false, || matches(3, 4)),
            HitOutcome::Target
        );
        assert_eq!(
            hit_outcome_for_element("AXLink", false, || matches(2, 4)),
            HitOutcome::Other
        );
        assert_eq!(
            hit_outcome_for_element("AXLink", true, || panic!("must skip when already matched")),
            HitOutcome::Target
        );
        assert_eq!(
            hit_outcome_for_element("AXButton", false, || {
                panic!("must not check enclosing text for non-link")
            }),
            HitOutcome::Other
        );
    }

    #[test]
    fn window_observation_reuses_single_description_and_preserves_refusals() {
        let want = WindowFingerprint {
            window_id: 7,
            pid: 42,
            frame: Rect::new(10.0, 20.0, 800.0, 600.0),
            scale: 2.0,
        };
        let desc = |pid, is_on_screen, x, y, width, height| crate::windows::WindowDescription {
            window_id: 7,
            pid,
            app_name: "App".into(),
            title: "Main".into(),
            bounds: crate::windows::WindowBounds {
                x,
                y,
                width,
                height,
            },
            layer: 0,
            is_on_screen,
            alpha: 1.0,
        };

        // Missing window skips space lookup and refuses.
        let missing = window_observation_with(None, &want, |_| {
            panic!("missing window must not query Space membership")
        });
        assert_eq!(
            verify_window(&want, &missing, PointerDelivery::Background),
            Verdict::refuse(Reason::WindowChanged, "the window is gone")
        );

        // Off-screen window skips space lookup and refuses as NotVisible.
        let off_screen = window_observation_with(
            Some(desc(42, false, 10.0, 20.0, 800.0, 600.0)),
            &want,
            |_| panic!("off-screen window must not query Space membership"),
        );
        assert_eq!(
            verify_window(&want, &off_screen, PointerDelivery::Background),
            Verdict::refuse(
                Reason::NotVisible,
                "the window is minimized or not on screen"
            )
        );

        // Off-Space window calls space lookup once on the existing description.
        let mut space_calls = 0usize;
        let off_space = window_observation_with(
            Some(desc(42, true, 10.0, 20.0, 800.0, 600.0)),
            &want,
            |info| {
                space_calls += 1;
                assert_eq!(info.window_id, 7);
                Some(false)
            },
        );
        assert_eq!(space_calls, 1);
        assert_eq!(
            verify_window(&want, &off_space, PointerDelivery::Background),
            Verdict::refuse(
                Reason::NotVisible,
                "the window is minimized or not on screen"
            )
        );

        // Foreign PID refuses as WindowChanged.
        let foreign = window_observation_with(
            Some(desc(99, true, 10.0, 20.0, 800.0, 600.0)),
            &want,
            |_| Some(true),
        );
        assert_eq!(
            verify_window(&want, &foreign, PointerDelivery::Background),
            Verdict::refuse(
                Reason::WindowChanged,
                "the window belongs to another process now"
            )
        );

        // Resized window refuses on both background and screen delivery.
        let resized = window_observation_with(
            Some(desc(42, true, 10.0, 20.0, 640.0, 480.0)),
            &want,
            |_| Some(true),
        );
        assert_eq!(
            verify_window(&want, &resized, PointerDelivery::Background),
            Verdict::refuse(
                Reason::WindowChanged,
                "the window was 800x600 and is now 640x480"
            )
        );

        // Moved window refuses on foreground (screen) delivery.
        let moved = window_observation_with(
            Some(desc(42, true, 100.0, 200.0, 800.0, 600.0)),
            &want,
            |_| Some(true),
        );
        assert_eq!(
            verify_window(&want, &moved, PointerDelivery::Screen),
            Verdict::refuse(Reason::WindowChanged, "the window moved")
        );
    }
}
