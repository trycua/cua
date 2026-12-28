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

use super::{displays, sck};
use crate::{
    permissions::dock::Screen,
    windows::{
        describe_window, is_description_indicator_shaped, is_open_save_panel, is_visible_window,
        on_screen_descriptions, window_sharing_indicator_ids, window_sharing_indicator_ids_in,
        WindowBounds, WindowDescription, DOCK_WINDOW_LAYER,
    },
};
use cua_driver_core::{
    image_utils::{CapturedImage, RgbaFrame},
    os_backend::{backing_scale, AttemptOutcome, RawCapture, ShotAttempt},
};
use image::ImageFormat;
use std::{
    collections::HashSet,
    ffi::CString,
    fmt,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::ffi::OsStrExt,
    },
    path::{Component, Path},
    time::Duration,
};

/// Published backend name reported in [`ShotAttempt::backend`].
pub(super) const BACKEND_NAME: &str = "shared_display";

/// Upper bound on accepted staged display-frame PNG files (32 MiB).
const MAX_DISPLAY_FRAME_BYTES: usize = 32 * 1024 * 1024;
/// Required owner UID for a staged display-frame file and its intermediate
/// directories beneath the daemon socket directory.
const REQUIRED_OWNER_UID: u32 = 0;
/// Bundle identifier of macOS's Dock process.
const DOCK_BUNDLE_ID: &str = "com.apple.dock";
/// `kCGWindowOwnerName` and `kCGWindowName` of macOS's full-display Dock
/// backing window.
const DOCK_WINDOW_NAME: &str = "Dock";
/// Maximum wait when reading the main screen's `visibleFrame` on thread 0.
const VISIBLE_FRAME_TIMEOUT: Duration = Duration::from_millis(100);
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
    Occluded(OcclusionReason),
    InvalidFrame,
    ScaleMismatch,
    Stale,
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
        }
    }
}

/// Build the diagnostic [`ShotAttempt`] recorded when [`try_crop_window`]
/// declines a staged display frame.
pub(super) fn skip_attempt(reason: SkipReason, ms: u64) -> ShotAttempt {
    ShotAttempt {
        backend: BACKEND_NAME,
        ms,
        outcome: AttemptOutcome::Skipped,
        retake: false,
        detail: Some(reason.to_string()),
    }
}

/// Attempt to satisfy a window capture by cropping `seen` out of a verified
/// pre-captured main-display PNG at `path` under `root`.
///
/// Returns `Err(SkipReason)` whenever the window is not strictly eligible or
/// the file cannot be verified, so callers record the skip and fall back to
/// native capture.
pub(super) fn try_crop_window(
    seen: &WindowDescription,
    off_space: bool,
    root: &Path,
    path: &Path,
) -> Result<(RawCapture, WindowDescription), SkipReason> {
    check_crop_candidate(seen, off_space)?;
    let displays = displays::active();
    let (display, local) =
        displays::holding(seen, &displays).ok_or(SkipReason::NotContainedInDisplay)?;
    if !display.main {
        return Err(SkipReason::NotMainDisplay);
    }
    if crate::input::skylight::query_window_parent(seen.window_id) != Some(None) {
        return Err(SkipReason::HasParent);
    }
    if is_open_save_panel(seen) {
        return Err(SkipReason::OpenSavePanel);
    }
    check_unoccluded(seen, &display.frame, &on_screen_descriptions())?;
    let png = read_verified_png(root, path, REQUIRED_OWNER_UID).ok_or(SkipReason::InvalidFrame)?;
    let raw = crop_window_from_png(&png, &display.frame, display.scale, &local)?;
    let now = verify_unchanged(seen, describe_window(seen.window_id))?;
    Ok((raw, now))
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
/// bar, so callers must also confirm the PID is `com.apple.dock` and `target`
/// remains wholly inside the display's usable `visibleFrame`.
fn is_dock_backing_window(window: &WindowDescription, display_frame: &WindowBounds) -> bool {
    window.layer == DOCK_WINDOW_LAYER
        && window.app_name == DOCK_WINDOW_NAME
        && window.title == DOCK_WINDOW_NAME
        && rects_match(&window.bounds, display_frame)
}

fn is_dock_process(pid: i32) -> bool {
    crate::apps::bundle_id_for_pid(pid).as_deref() == Some(DOCK_BUNDLE_ID)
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

fn main_display_visible_frame(display_frame: &WindowBounds) -> Option<WindowBounds> {
    if !crate::session::has_graphic_access() {
        return None;
    }
    let read = || {
        objc2::rc::autoreleasepool(|_| {
            crate::permissions::settings_window::screens()
                .into_iter()
                .next()
        })
    };
    let primary = if objc2_foundation::MainThreadMarker::new().is_some() {
        read()
    } else {
        crate::ax::main_thread::run_on_main_queue(
            VISIBLE_FRAME_TIMEOUT,
            crate::ax::main_thread::main_queue_pumped(),
            read,
        )
        .ok()
        .flatten()
    }?;
    visible_frame_in_cg_coords(primary, display_frame)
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
fn check_unoccluded(
    target: &WindowDescription,
    display_frame: &WindowBounds,
    front_to_back: &[WindowDescription],
) -> Result<(), SkipReason> {
    check_unoccluded_with(
        target,
        display_frame,
        front_to_back,
        is_dock_process,
        || main_display_visible_frame(display_frame),
        crate::input::skylight::query_window_parent,
        window_sharing_indicator_ids_in,
        window_sharing_indicator_ids,
    )
}

#[allow(clippy::too_many_arguments)]
fn check_unoccluded_with(
    target: &WindowDescription,
    display_frame: &WindowBounds,
    front_to_back: &[WindowDescription],
    mut is_dock_pid: impl FnMut(i32) -> bool,
    mut visible_frame: impl FnMut() -> Option<WindowBounds>,
    mut window_parent: impl FnMut(u32) -> Option<Option<u32>>,
    mut indicators_in: impl FnMut(&[WindowDescription]) -> HashSet<u32>,
    mut all_indicators: impl FnMut() -> HashSet<u32>,
) -> Result<(), SkipReason> {
    let mut cached_visible: Option<Option<WindowBounds>> = None;
    let mut cached_indicators_in: Option<HashSet<u32>> = None;
    let mut cached_all_indicators: Option<HashSet<u32>> = None;
    for window in front_to_back {
        if window.window_id == target.window_id {
            return if window.pid == target.pid && window.is_on_screen {
                Ok(())
            } else {
                Err(SkipReason::Stale)
            };
        }
        if !is_visible_window(window)
            || window.layer < 0
            || !rects_intersect(&window.bounds, &target.bounds)
        {
            continue;
        }
        if is_dock_backing_window(window, display_frame) && is_dock_pid(window.pid) {
            let usable = cached_visible.get_or_insert_with(&mut visible_frame);
            return match usable.as_ref() {
                Some(usable) if rect_contains(usable, &target.bounds) => continue,
                Some(_) => Err(SkipReason::Occluded(OcclusionReason::DockStrip)),
                None => Err(SkipReason::Occluded(
                    OcclusionReason::DockVisibleFrameUnavailable,
                )),
            };
        }
        if is_sharing_indicator_candidate(window, target)
            && window_parent(window.window_id) == Some(Some(target.window_id))
        {
            // Check the already-read on-screen list first; only fall back to
            // the full window list when still unconfirmed, because AppKit's
            // theme-widget service window can be reported off screen.
            let in_list = cached_indicators_in.get_or_insert_with(|| indicators_in(front_to_back));
            let confirmed = in_list.contains(&window.window_id)
                || cached_all_indicators
                    .get_or_insert_with(&mut all_indicators)
                    .contains(&window.window_id);
            if confirmed {
                continue;
            }
        }
        return Err(SkipReason::Occluded(OcclusionReason::Window {
            layer: window.layer,
        }));
    }
    Err(SkipReason::Stale)
}

/// Open and read `path` strictly below `root` without following any symlink at
/// any component beneath `root`. Requires at least one intermediate directory
/// and verifies every traversed subdirectory plus the final regular file are
/// owned by `required_owner` and not writable by group or other.
fn read_verified_png(root: &Path, path: &Path, required_owner: u32) -> Option<Vec<u8>> {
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
    let decoded = image::load_from_memory_with_format(png_bytes, ImageFormat::Png)
        .map_err(|_| SkipReason::InvalidFrame)?
        .to_rgba8();
    let (img_w, img_h) = decoded.dimensions();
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

    let src = decoded.as_raw();
    let src_stride = usize::try_from(img_w)
        .ok()
        .and_then(|w| w.checked_mul(4))
        .ok_or(SkipReason::InvalidFrame)?;
    let dst_stride = usize::try_from(pw)
        .ok()
        .and_then(|w| w.checked_mul(4))
        .ok_or(SkipReason::InvalidFrame)?;
    let x_off = usize::try_from(px)
        .ok()
        .and_then(|x| x.checked_mul(4))
        .ok_or(SkipReason::InvalidFrame)?;
    let ph_usize = usize::try_from(ph).map_err(|_| SkipReason::InvalidFrame)?;
    let py_usize = usize::try_from(py).map_err(|_| SkipReason::InvalidFrame)?;
    let total = dst_stride
        .checked_mul(ph_usize)
        .ok_or(SkipReason::InvalidFrame)?;
    let mut rgba = Vec::with_capacity(total);
    for row in 0..ph_usize {
        let start = py_usize
            .checked_add(row)
            .and_then(|y| y.checked_mul(src_stride))
            .and_then(|y| y.checked_add(x_off))
            .ok_or(SkipReason::InvalidFrame)?;
        let end = start
            .checked_add(dst_stride)
            .ok_or(SkipReason::InvalidFrame)?;
        rgba.extend_from_slice(src.get(start..end).ok_or(SkipReason::InvalidFrame)?);
    }
    Ok(RawCapture {
        image: CapturedImage::Rgba(RgbaFrame {
            width: pw,
            height: ph,
            rgba,
        }),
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

        let declined = try_crop_window(
            &seen,
            true,
            Path::new("/var/tmp/sockdir"),
            Path::new("/var/tmp/sockdir/stage/frame.png"),
        )
        .err()
        .expect("off-space candidate must be skipped");
        assert_eq!(declined, SkipReason::OffSpace);

        for (reason, expected) in [
            (
                SkipReason::Occluded(OcclusionReason::Window { layer: 0 }),
                "occluded: layer 0",
            ),
            (
                SkipReason::Occluded(OcclusionReason::DockStrip),
                "occluded: dock",
            ),
            (
                SkipReason::Occluded(OcclusionReason::DockVisibleFrameUnavailable),
                "occluded: dock_visible_frame_unavailable",
            ),
            (SkipReason::InvalidFrame, "invalid_frame"),
            (SkipReason::ScaleMismatch, "scale_mismatch"),
            (SkipReason::Stale, "stale"),
            (declined, "off_space"),
        ] {
            let attempt = skip_attempt(reason, 2);
            assert_eq!(attempt.backend, "shared_display");
            assert_eq!(attempt.ms, 2);
            assert_eq!(attempt.outcome, AttemptOutcome::Skipped);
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
        let CapturedImage::Rgba(frame) = cropped.image else {
            panic!("expected RGBA frame");
        };
        assert_eq!((frame.width, frame.height), (30, 25));
        assert_eq!(&frame.rgba[0..4], &[10, 20, 42, 255]);
        let last = ((24 * 30) + 29) * 4;
        assert_eq!(&frame.rgba[last..last + 4], &[39, 44, 42, 255]);

        let png_2x = encode_rgba_png(200, 160, |x, y| [x as u8, y as u8, 99, 255]);
        let cropped_2x = crop_window_from_png(&png_2x, &display, Some(2.0), &local).unwrap();
        assert_eq!(cropped_2x.native, (60, 50));
        let CapturedImage::Rgba(frame_2x) = cropped_2x.image else {
            panic!("expected RGBA frame");
        };
        assert_eq!(&frame_2x.rgba[0..4], &[20, 40, 99, 255]);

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
}
