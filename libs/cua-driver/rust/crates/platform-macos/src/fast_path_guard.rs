// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! macOS side of the fast path: record fingerprints and the window image at
//! read time, and read the live state at act time for the shared guards in
//! `cua_driver_core::fast_path`.
//!
//! With `fast_path` off (the default) every entry point returns at once and
//! nothing is recorded.

use crate::ax::bindings::{
    ancestry, copy_children, copy_element_attr, copy_string_attr, element_screen_rect,
    kAXErrorInvalidUIElement, read_attr, string_of, AXUIElementRef, Ax,
};
use crate::ax::tree::{title_element_text, title_or_title_element, AXNode};
use cua_driver_core::fast_path::{
    self as fp,
    classify::HitInfo,
    fingerprint::{ElementFingerprint, ElementObservation, HitOutcome},
    guard::{self, Outcome, PointNative},
    pixel::GrayImage,
    pixel_guard::CropSource,
    store::{GuardStore, ReadImage, SnapshotFingerprints},
    window::{WindowFingerprint, WindowObservation},
    wire, Rect,
};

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

/// Whether [`read_image`] will keep this read's pixels. Act-time crops are
/// compared with them one to one, so that capture must be at native size.
pub fn needs_native_image() -> bool {
    fp::mode().checks()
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
/// after activation by [`guard::ensure_uncovered`].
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

/// The token path: check the cached element against its fingerprint.
/// `pixel` is true when the action is delivered as a pointer event at the
/// element's centre (middle click, multiple clicks or a pixel-routed AXLink).
pub(crate) fn guard_element(
    store: &GuardStore,
    pid: i32,
    window_id: u32,
    token: (u32, usize),
    element: &Ax,
    target: &crate::ax::snapshot::ClickTarget<'_>,
    pixel: bool,
) -> Outcome {
    let identity = target.identity;
    let now = || ElementObservation {
        valid: true,
        role: Some(identity.role.clone()),
        label: label_of(identity.title.as_deref(), identity.description.as_deref()),
        identifier: identity.identifier.clone().filter(|s| !s.is_empty()),
        frame: target.frame.map(Rect::from_array),
        ..Default::default()
    };
    let hit_test = |(x, y)| match hit_test(pid, x, y) {
        Some(hit) => guard::hit_outcome(
            &identity.role,
            unsafe { is_self_or_ancestor(*hit, **element) },
            &hit,
            element,
            |e| unsafe { copy_element_attr(**e, "AXParent") },
            |e| unsafe { copy_string_attr(**e, "AXRole") },
        ),
        None => HitOutcome::Nothing,
    };
    let hit_test = pixel.then_some(hit_test);
    guard::guard_element(store, pid, u64::from(window_id), token, now, hit_test)
}

/// The live window and element under a point.
pub(crate) struct Point {
    pub(crate) pid: i32,
    pub(crate) window_id: u32,
}

impl PointNative for Point {
    type Hit = Ax;

    fn window(&self, want: &WindowFingerprint) -> WindowObservation {
        window_observation(self.window_id, want)
    }

    fn hit(&self, (x, y): (f64, f64)) -> Option<Ax> {
        hit_test(self.pid, x, y)
    }

    fn describe(&self, hit: &Ax) -> HitInfo {
        unsafe { hit_info(**hit) }
    }

    fn matches(&self, hit: &Ax, want: &ElementFingerprint) -> bool {
        unsafe { matches_fingerprint(**hit, want) }
    }

    fn crops(&self, size: (usize, usize)) -> impl CropSource {
        WindowCrops {
            window_id: self.window_id,
            size,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cua_driver_core::fast_path::{
        reason::{Reason, Verdict},
        window::{verify_window, PointerDelivery},
    };

    #[test]
    fn label_prefers_title_then_description() {
        assert_eq!(label_of(Some(" Save "), Some("x")).as_deref(), Some("Save"));
        assert_eq!(label_of(Some(""), Some("2")).as_deref(), Some("2"));
        assert_eq!(label_of(None, Some("  ")), None);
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
