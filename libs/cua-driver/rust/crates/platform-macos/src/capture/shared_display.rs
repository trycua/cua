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
//! window change returns `None` so the caller falls through cleanly to the
//! standard native capture route.

use super::{displays, sck};
use crate::windows::{
    describe_window, is_open_save_panel, on_screen_descriptions, WindowBounds, WindowDescription,
};
use cua_driver_core::{
    image_utils::{CapturedImage, RgbaFrame},
    os_backend::{backing_scale, RawCapture},
};
use image::ImageFormat;
use std::{
    ffi::CString,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::ffi::OsStrExt,
    },
    path::{Component, Path},
};

/// Upper bound on accepted staged display-frame PNG files (32 MiB).
const MAX_DISPLAY_FRAME_BYTES: usize = 32 * 1024 * 1024;
/// Required owner UID for a staged display-frame file and its intermediate
/// directories beneath the daemon socket directory.
const REQUIRED_OWNER_UID: u32 = 0;

/// Attempt to satisfy a window capture by cropping `seen` out of a verified
/// pre-captured main-display PNG at `path` under `root`.
///
/// Returns `None` whenever the window is not strictly eligible or the file
/// cannot be verified, so callers fall back to native capture.
pub(super) fn try_crop_window(
    seen: &WindowDescription,
    off_space: bool,
    root: &Path,
    path: &Path,
) -> Option<(RawCapture, WindowDescription)> {
    if !is_crop_candidate(seen, off_space) {
        return None;
    }
    let displays = displays::active();
    let (display, local) = displays::holding(seen, &displays)?;
    if !display.main {
        return None;
    }
    if crate::input::skylight::query_window_parent(seen.window_id) != Some(None) {
        return None;
    }
    if is_open_save_panel(seen) {
        return None;
    }
    if !is_unoccluded(seen, &on_screen_descriptions()) {
        return None;
    }
    let png = read_verified_png(root, path, REQUIRED_OWNER_UID)?;
    let raw = crop_window_from_png(&png, &display.frame, display.scale, &local)?;
    let now = describe_window(seen.window_id)?;
    if !sck::same(seen, &now) {
        return None;
    }
    Some((raw, now))
}

fn is_crop_candidate(seen: &WindowDescription, off_space: bool) -> bool {
    !off_space && seen.layer == 0 && seen.is_on_screen && seen.alpha > 0.0
}

fn rects_intersect(a: &WindowBounds, b: &WindowBounds) -> bool {
    a.width.is_finite()
        && a.height.is_finite()
        && b.width.is_finite()
        && b.height.is_finite()
        && a.width > 0.0
        && a.height > 0.0
        && b.width > 0.0
        && b.height > 0.0
        && a.x < b.x + b.width
        && a.x + a.width > b.x
        && a.y < b.y + b.height
        && a.y + a.height > b.y
}

/// True when `target` appears on screen in `front_to_back` with matching owner
/// PID and no visible, non-desktop-layer window in front of it intersects its
/// bounds. Fails closed when `target` is absent.
fn is_unoccluded(target: &WindowDescription, front_to_back: &[WindowDescription]) -> bool {
    for window in front_to_back {
        if window.window_id == target.window_id {
            return window.pid == target.pid && window.is_on_screen;
        }
        if window.is_on_screen
            && window.alpha > 0.0
            && window.layer >= 0
            && rects_intersect(&window.bounds, &target.bounds)
        {
            return false;
        }
    }
    false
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
) -> Option<RawCapture> {
    let decoded = image::load_from_memory_with_format(png_bytes, ImageFormat::Png)
        .ok()?
        .to_rgba8();
    let (img_w, img_h) = decoded.dimensions();
    let scale = backing_scale((display_frame.width, display_frame.height), (img_w, img_h)).ok()?;
    if let Some(expected) = display_scale {
        if !expected.is_finite() || (scale - expected).abs() > 0.01 {
            return None;
        }
    }
    let px = round_u32(local.x * scale)?;
    let py = round_u32(local.y * scale)?;
    let pw = round_u32(local.width * scale)?;
    let ph = round_u32(local.height * scale)?;
    if pw == 0 || ph == 0 {
        return None;
    }
    if px.checked_add(pw)? > img_w || py.checked_add(ph)? > img_h {
        return None;
    }
    backing_scale((local.width, local.height), (pw, ph)).ok()?;

    let src = decoded.as_raw();
    let src_stride = usize::try_from(img_w).ok()?.checked_mul(4)?;
    let dst_stride = usize::try_from(pw).ok()?.checked_mul(4)?;
    let x_off = usize::try_from(px).ok()?.checked_mul(4)?;
    let total = dst_stride.checked_mul(usize::try_from(ph).ok()?)?;
    let mut rgba = Vec::with_capacity(total);
    for row in 0..usize::try_from(ph).ok()? {
        let start = (usize::try_from(py).ok()? + row)
            .checked_mul(src_stride)?
            .checked_add(x_off)?;
        let end = start.checked_add(dst_stride)?;
        rgba.extend_from_slice(src.get(start..end)?);
    }
    Some(RawCapture {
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

    #[test]
    fn crop_candidate_rejects_non_positive_and_nan_alpha() {
        let visible = win(1, 100, (0.0, 0.0, 200.0, 150.0), 0, true, 1.0);
        assert!(is_crop_candidate(&visible, false));
        assert!(!is_crop_candidate(&visible, true));
        for alpha in [0.0, -0.0, -0.5, f64::NAN] {
            let candidate = win(1, 100, (0.0, 0.0, 200.0, 150.0), 0, true, alpha);
            assert!(!is_crop_candidate(&candidate, false), "alpha={alpha:?}");
        }
    }

    #[test]
    fn occlusion_check_fails_closed_on_missing_or_covered_window() {
        let target = win(10, 100, (100.0, 100.0, 400.0, 300.0), 0, true, 1.0);
        let menubar = win(1, 20, (0.0, 0.0, 1600.0, 25.0), 24, true, 1.0);
        let hidden_overlay = win(2, 30, (100.0, 100.0, 400.0, 300.0), 0, true, 0.0);
        let wallpaper = win(3, 20, (0.0, 0.0, 1600.0, 1200.0), -20, true, 1.0);
        let off_screen = win(4, 30, (100.0, 100.0, 400.0, 300.0), 0, false, 1.0);
        let cover = win(5, 40, (450.0, 350.0, 200.0, 200.0), 0, true, 1.0);
        let behind = win(6, 50, (120.0, 120.0, 200.0, 200.0), 0, true, 1.0);

        assert!(is_unoccluded(
            &target,
            &[
                menubar.clone(),
                hidden_overlay,
                wallpaper,
                off_screen,
                target.clone(),
                behind,
            ]
        ));
        assert!(!is_unoccluded(&target, &[menubar, cover, target.clone()]));
        assert!(!is_unoccluded(&target, &[]));
        let wrong_pid = win(10, 999, (100.0, 100.0, 400.0, 300.0), 0, true, 1.0);
        assert!(!is_unoccluded(&target, &[wrong_pid]));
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

        assert!(crop_window_from_png(&png_1x, &display, Some(2.0), &local).is_none());
        let oob = WindowBounds {
            x: 80.0,
            y: 0.0,
            width: 30.0,
            height: 20.0,
        };
        assert!(crop_window_from_png(&png_1x, &display, Some(1.0), &oob).is_none());
        assert!(crop_window_from_png(b"not a png", &display, Some(1.0), &local).is_none());
        let wrong_display = WindowBounds {
            x: 0.0,
            y: 0.0,
            width: 120.0,
            height: 80.0,
        };
        assert!(crop_window_from_png(&png_1x, &wrong_display, Some(1.0), &local).is_none());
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
