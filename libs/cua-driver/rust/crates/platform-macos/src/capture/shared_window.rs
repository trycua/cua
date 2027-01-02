// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Single-window capture fast path backed by a verified, pre-captured window
//! PNG staged by a trusted caller that already captures the desktop.
//!
//! Unlike [`super::shared_display`], a staged window frame contains the target
//! window alone (`composited: false`) rather than a full-display composite, so
//! it does not require occlusion checking or WindowServer queries. It is
//! accepted only when all seven fail-closed checks pass (file verification,
//! window identity, bounds, eligibility, size and scale, `CLOCK_UPTIME_RAW`
//! freshness, and non-transparent content). Any failure returns
//! `Err(SkipReason)` so the caller records a skipped `ShotAttempt` and falls
//! through cleanly to the staged display frame or native capture.

use super::{
    pixels,
    shared_display::{png_dimensions, read_verified_png, SkipReason, REQUIRED_OWNER_UID},
};
use crate::windows::{WindowBounds, WindowDescription};
use cua_driver_core::{
    image_utils::RgbaFrame,
    os::{backing_scale, AttemptOutcome, RawCapture, ShotAttempt},
    window_frame_info::{WindowFrameInfo, WINDOW_FRAME_INFO_VERSION},
};
use std::{path::Path, time::Duration};

/// Published backend name reported in [`ShotAttempt::backend`].
pub(super) const BACKEND_NAME: &str = "shared_window";

/// Maximum accepted age of a staged window frame relative to
/// `CLOCK_UPTIME_RAW`.
pub(super) const WINDOW_FRAME_MAX_AGE: Duration = Duration::from_millis(5_000);

/// Largest allowed per-edge difference (points) between the staged window's
/// bounds and `seen.bounds`.
const BOUNDS_TOLERANCE_PT: f64 = 0.01;

/// Largest allowed difference between [`backing_scale`] and `info.scale`.
const SCALE_TOLERANCE: f64 = 0.01;

/// Current `CLOCK_UPTIME_RAW` timestamp in nanoseconds, or `None` if the
/// clock call fails or overflows `u64`.
pub(super) fn current_uptime_ns() -> Option<u64> {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a valid, aligned out-parameter.
    if unsafe { libc::clock_gettime(libc::CLOCK_UPTIME_RAW, &mut ts) } != 0 {
        return None;
    }
    let secs = u64::try_from(ts.tv_sec).ok()?;
    let nsecs = u64::try_from(ts.tv_nsec).ok()?;
    secs.checked_mul(1_000_000_000)?.checked_add(nsecs)
}

/// Build the diagnostic [`ShotAttempt`] recorded when [`try_use_window_frame`]
/// succeeds.
pub(super) fn ok_attempt(ms: u64) -> ShotAttempt {
    ShotAttempt {
        backend: BACKEND_NAME,
        ms,
        outcome: AttemptOutcome::Ok,
        retake: false,
        detail: None,
    }
}

/// Build the diagnostic [`ShotAttempt`] recorded when [`try_use_window_frame`]
/// declines a staged window frame.
pub(super) fn skip_attempt(reason: SkipReason, ms: u64) -> ShotAttempt {
    ShotAttempt {
        backend: BACKEND_NAME,
        ms,
        outcome: AttemptOutcome::Skipped,
        retake: false,
        detail: Some(reason.to_string()),
    }
}

/// Attempt to satisfy a window capture from a verified, root-owned single-window
/// PNG staged at `path` strictly beneath `root`.
///
/// Makes no WindowServer or IPC calls. Returns `Ok((raw, seen.clone()))` only
/// when every fail-closed check succeeds; callers return the pixels with
/// `composited: false`. Any refusal falls through to staged display-frame or
/// native capture with the remaining request budget untouched.
pub(super) fn try_use_window_frame(
    seen: &WindowDescription,
    off_space: bool,
    root: &Path,
    path: &Path,
    info: &WindowFrameInfo,
    now_uptime: u64,
) -> Result<(RawCapture, WindowDescription), SkipReason> {
    try_use_window_frame_with_owner(
        seen,
        off_space,
        root,
        path,
        info,
        now_uptime,
        REQUIRED_OWNER_UID,
    )
}

fn try_use_window_frame_with_owner(
    seen: &WindowDescription,
    off_space: bool,
    root: &Path,
    path: &Path,
    info: &WindowFrameInfo,
    now_uptime: u64,
    required_owner: u32,
) -> Result<(RawCapture, WindowDescription), SkipReason> {
    // Reject unsupported metadata version.
    if info.version != WINDOW_FRAME_INFO_VERSION {
        return Err(SkipReason::InvalidFrame);
    }

    // 4. Eligibility: on screen, not off_space, layer >= 0, alpha > 0.
    if off_space {
        return Err(SkipReason::OffSpace);
    }
    if !seen.is_on_screen {
        return Err(SkipReason::OffScreen);
    }
    if seen.layer < 0 {
        return Err(SkipReason::NonNormalLayer);
    }
    if !seen.alpha.is_finite() || seen.alpha <= 0.0 {
        return Err(SkipReason::Transparent);
    }

    // 2. Window identity: window_id, pid, and layer equal `seen`.
    let w = &info.window;
    if w.window_id != seen.window_id || w.pid != seen.pid || w.layer != seen.layer {
        return Err(SkipReason::Stale);
    }

    // 3. Bounds: equal `seen.bounds` within 0.01 pt (finite and positive).
    let info_bounds = WindowBounds {
        x: w.x,
        y: w.y,
        width: w.width,
        height: w.height,
    };
    if !bounds_match(&seen.bounds, &info_bounds) {
        return Err(SkipReason::Stale);
    }

    // 6. Freshness: 0 <= now_uptime - captured_uptime_ns <= 5_000 ms.
    let max_age_ns = u64::try_from(WINDOW_FRAME_MAX_AGE.as_nanos()).unwrap_or(u64::MAX);
    let age_ns = now_uptime
        .checked_sub(info.captured_uptime_ns)
        .ok_or(SkipReason::Stale)?;
    if age_ns > max_age_ns {
        return Err(SkipReason::Stale);
    }

    // 5a. Declared pixel dimensions and backing scale before reading/decoding.
    if info.pixel_width == 0
        || info.pixel_height == 0
        || info.pixel_width > pixels::MAX_DIM
        || info.pixel_height > pixels::MAX_DIM
    {
        return Err(SkipReason::InvalidFrame);
    }
    if !info.scale.is_finite() || info.scale <= 0.0 {
        return Err(SkipReason::ScaleMismatch);
    }
    let scale = backing_scale(
        (seen.bounds.width, seen.bounds.height),
        (info.pixel_width, info.pixel_height),
    )
    .map_err(|_| SkipReason::ScaleMismatch)?;
    if (scale - info.scale).abs() > SCALE_TOLERANCE {
        return Err(SkipReason::ScaleMismatch);
    }

    // 1. File: root-owned, strictly under `root`, no symlinks, <= 32 MiB.
    let png = read_verified_png(root, path, required_owner).ok_or(SkipReason::InvalidFrame)?;

    // 5b. PNG header matches declared pixel_width x pixel_height.
    if png_dimensions(&png) != Some((info.pixel_width, info.pixel_height)) {
        return Err(SkipReason::InvalidFrame);
    }

    // 7. Content: decode PNG and reject fully transparent frames.
    let image = RgbaFrame::from_png(&png).map_err(|_| SkipReason::InvalidFrame)?;
    if image.width != info.pixel_width || image.height != info.pixel_height {
        return Err(SkipReason::InvalidFrame);
    }
    if image.is_empty() || pixels::is_transparent(&image) {
        return Err(SkipReason::Transparent);
    }

    Ok((
        RawCapture {
            native: (image.width, image.height),
            image,
        },
        seen.clone(),
    ))
}

fn bounds_valid(b: &WindowBounds) -> bool {
    b.x.is_finite()
        && b.y.is_finite()
        && b.width.is_finite()
        && b.height.is_finite()
        && b.width > 0.0
        && b.height > 0.0
}

fn bounds_match(a: &WindowBounds, b: &WindowBounds) -> bool {
    bounds_valid(a)
        && bounds_valid(b)
        && (a.x - b.x).abs() <= BOUNDS_TOLERANCE_PT
        && (a.y - b.y).abs() <= BOUNDS_TOLERANCE_PT
        && (a.width - b.width).abs() <= BOUNDS_TOLERANCE_PT
        && (a.height - b.height).abs() <= BOUNDS_TOLERANCE_PT
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::{
        failure, route_after_shared_display, shared_display, try_staged_frames, Miss,
    };
    use cua_driver_core::{
        accessibility::Frame,
        os::{Extent, ShotRecorder},
        window_frame_info::CapturedWindow,
    };
    use image::{ImageBuffer, ImageFormat, Rgba};
    use std::{
        io::Cursor,
        os::unix::fs::{symlink, PermissionsExt},
        path::PathBuf,
        time::Instant,
    };
    use tempfile::TempDir;

    const NOW_NS: u64 = 100_000_000_000;

    fn encode_rgba_png(w: u32, h: u32, pixel: impl Fn(u32, u32) -> [u8; 4]) -> Vec<u8> {
        let mut buf = ImageBuffer::new(w, h);
        for y in 0..h {
            for x in 0..w {
                buf.put_pixel(x, y, Rgba(pixel(x, y)));
            }
        }
        let mut out = Cursor::new(Vec::new());
        buf.write_to(&mut out, ImageFormat::Png).unwrap();
        out.into_inner()
    }

    fn stage_file(bytes: &[u8]) -> (TempDir, PathBuf, PathBuf, u32) {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("sock");
        let sub = root.join("stage");
        std::fs::create_dir_all(&sub).unwrap();
        let path = sub.join("window.png");
        std::fs::write(&path, bytes).unwrap();
        std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        // SAFETY: `geteuid` has no preconditions or side effects.
        let uid = unsafe { libc::geteuid() };
        (tmp, root, path, uid)
    }

    fn sample_seen() -> WindowDescription {
        WindowDescription {
            window_id: 42,
            pid: 1234,
            app_name: "Demo".into(),
            title: "Main".into(),
            bounds: WindowBounds {
                x: 10.0,
                y: 20.0,
                width: 4.0,
                height: 3.0,
            },
            layer: 0,
            is_on_screen: true,
            alpha: 1.0,
        }
    }

    fn sample_info() -> WindowFrameInfo {
        WindowFrameInfo {
            version: WINDOW_FRAME_INFO_VERSION,
            window: CapturedWindow {
                window_id: 42,
                pid: 1234,
                layer: 0,
                x: 10.0,
                y: 20.0,
                width: 4.0,
                height: 3.0,
            },
            pixel_width: 8,
            pixel_height: 6,
            scale: 2.0,
            captured_uptime_ns: NOW_NS - 1_000_000_000,
        }
    }

    #[test]
    fn accepts_valid_frame_with_exact_pixels_and_composited_false() {
        let png = encode_rgba_png(8, 6, |x, y| [x as u8 * 20, y as u8 * 30, 99, 255]);
        let (_tmp, root, path, uid) = stage_file(&png);
        let seen = sample_seen();
        let info = sample_info();

        let (raw, verified) =
            try_use_window_frame_with_owner(&seen, false, &root, &path, &info, NOW_NS, uid)
                .expect("valid window frame accepted");
        let expected_pixels = raw.image.pixels.clone();
        assert_eq!(raw.native, (8, 6));
        assert_eq!(verified, seen);
        assert_eq!(&expected_pixels[..4], &[0, 0, 99, 255]);
        assert_eq!(
            &expected_pixels[(2 * 8 + 3) * 4..(2 * 8 + 3) * 4 + 4],
            &[60, 60, 99, 255]
        );

        // Through `try_staged_frames`, display capture is never called and
        // `composited` is `false` with backend `"shared_window"`.
        let recorder = ShotRecorder::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        let (read, out_desc) = try_staged_frames(
            Some(()),
            Some(()),
            deadline,
            &recorder,
            |()| Ok((raw, verified)),
            |(), _| panic!("display frame must not be queried when window frame succeeds"),
        )
        .expect("staged window frame returned");
        let shot = read.shot.expect("ok shot");
        assert!(!shot.composited);
        assert_eq!(shot.pixels.native, (8, 6));
        assert_eq!(shot.pixels.image.pixels, expected_pixels);
        assert_eq!(
            shot.extent,
            Extent::At(Frame::Points([10.0, 20.0, 4.0, 3.0]))
        );
        assert_eq!(out_desc, Some(seen));
        assert_eq!(read.attempts.len(), 1);
        assert_eq!(read.attempts[0].backend, BACKEND_NAME);
        assert_eq!(read.attempts[0].outcome, AttemptOutcome::Ok);
        assert_eq!(read.attempts[0].detail, None);
    }

    #[test]
    fn check_1_file_verification_refuses_unsafe_or_missing_files() {
        let png = encode_rgba_png(8, 6, |_, _| [10, 20, 30, 255]);
        let (tmp, root, path, uid) = stage_file(&png);
        let seen = sample_seen();
        let info = sample_info();

        // Wrong owner.
        assert_eq!(
            try_use_window_frame_with_owner(
                &seen,
                false,
                &root,
                &path,
                &info,
                NOW_NS,
                uid.wrapping_add(1),
            )
            .err(),
            Some(SkipReason::InvalidFrame)
        );
        if uid != REQUIRED_OWNER_UID {
            assert_eq!(
                try_use_window_frame(&seen, false, &root, &path, &info, NOW_NS).err(),
                Some(SkipReason::InvalidFrame)
            );
        }

        // Directly under root (no caller-owned subdirectory).
        let shallow = root.join("window.png");
        std::fs::write(&shallow, &png).unwrap();
        assert_eq!(
            try_use_window_frame_with_owner(&seen, false, &root, &shallow, &info, NOW_NS, uid)
                .err(),
            Some(SkipReason::InvalidFrame)
        );

        // Traversal via `..` and outside root.
        let escaped = root
            .join("stage")
            .join("..")
            .join("stage")
            .join("window.png");
        assert_eq!(
            try_use_window_frame_with_owner(&seen, false, &root, &escaped, &info, NOW_NS, uid)
                .err(),
            Some(SkipReason::InvalidFrame)
        );
        let outside = tmp.path().join("outside.png");
        std::fs::write(&outside, &png).unwrap();
        assert_eq!(
            try_use_window_frame_with_owner(&seen, false, &root, &outside, &info, NOW_NS, uid)
                .err(),
            Some(SkipReason::InvalidFrame)
        );

        // Relative path and missing file.
        assert_eq!(
            try_use_window_frame_with_owner(
                &seen,
                false,
                &root,
                Path::new("stage/window.png"),
                &info,
                NOW_NS,
                uid,
            )
            .err(),
            Some(SkipReason::InvalidFrame)
        );
        assert_eq!(
            try_use_window_frame_with_owner(
                &seen,
                false,
                &root,
                &root.join("stage/missing.png"),
                &info,
                NOW_NS,
                uid,
            )
            .err(),
            Some(SkipReason::InvalidFrame)
        );

        // Symlinked file and symlinked subdirectory.
        let file_link = root.join("stage/link.png");
        symlink(&path, &file_link).unwrap();
        assert_eq!(
            try_use_window_frame_with_owner(&seen, false, &root, &file_link, &info, NOW_NS, uid)
                .err(),
            Some(SkipReason::InvalidFrame)
        );
        let dir_link = root.join("stage_link");
        symlink(root.join("stage"), &dir_link).unwrap();
        assert_eq!(
            try_use_window_frame_with_owner(
                &seen,
                false,
                &root,
                &dir_link.join("window.png"),
                &info,
                NOW_NS,
                uid,
            )
            .err(),
            Some(SkipReason::InvalidFrame)
        );

        // Oversized (> 32 MiB) sparse file.
        let huge = root.join("stage/huge.png");
        let file = std::fs::File::create(&huge).unwrap();
        file.set_len(32 * 1024 * 1024 + 1).unwrap();
        std::fs::set_permissions(&huge, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            try_use_window_frame_with_owner(&seen, false, &root, &huge, &info, NOW_NS, uid).err(),
            Some(SkipReason::InvalidFrame)
        );

        // Group-writable file.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o664)).unwrap();
        assert_eq!(
            try_use_window_frame_with_owner(&seen, false, &root, &path, &info, NOW_NS, uid).err(),
            Some(SkipReason::InvalidFrame)
        );
    }

    #[test]
    fn check_2_window_identity_and_version_must_match() {
        let png = encode_rgba_png(8, 6, |_, _| [10, 20, 30, 255]);
        let (_tmp, root, path, uid) = stage_file(&png);
        let seen = sample_seen();

        let mut wrong_version = sample_info();
        wrong_version.version = 2;
        assert_eq!(
            try_use_window_frame_with_owner(
                &seen,
                false,
                &root,
                &path,
                &wrong_version,
                NOW_NS,
                uid
            )
            .err(),
            Some(SkipReason::InvalidFrame)
        );

        let mut wrong_id = sample_info();
        wrong_id.window.window_id = 43;
        let mut wrong_pid = sample_info();
        wrong_pid.window.pid = 9999;
        let mut wrong_layer = sample_info();
        wrong_layer.window.layer = 1;
        for bad in [wrong_id, wrong_pid, wrong_layer] {
            assert_eq!(
                try_use_window_frame_with_owner(&seen, false, &root, &path, &bad, NOW_NS, uid)
                    .err(),
                Some(SkipReason::Stale),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn check_3_bounds_must_match_within_tolerance() {
        let png = encode_rgba_png(8, 6, |_, _| [10, 20, 30, 255]);
        let (_tmp, root, path, uid) = stage_file(&png);
        let seen = sample_seen();

        // Within 0.01 pt passes.
        let mut close = sample_info();
        close.window.x += 0.005;
        close.window.y -= 0.005;
        close.window.width += 0.005;
        close.window.height -= 0.005;
        assert!(
            try_use_window_frame_with_owner(&seen, false, &root, &path, &close, NOW_NS, uid)
                .is_ok()
        );

        // Exceeding 0.01 pt on any edge or non-finite/non-positive fails.
        let cases: Vec<fn(&mut WindowFrameInfo)> = vec![
            |i| i.window.x += 0.02,
            |i| i.window.y -= 0.02,
            |i| i.window.width += 0.02,
            |i| i.window.height -= 0.02,
            |i| i.window.x = f64::NAN,
            |i| i.window.width = 0.0,
            |i| i.window.height = -3.0,
        ];
        for mutate in cases {
            let mut bad = sample_info();
            mutate(&mut bad);
            assert_eq!(
                try_use_window_frame_with_owner(&seen, false, &root, &path, &bad, NOW_NS, uid)
                    .err(),
                Some(SkipReason::Stale)
            );
        }
    }

    #[test]
    fn check_4_eligibility_enforces_screen_space_layer_and_alpha() {
        let png = encode_rgba_png(8, 6, |_, _| [10, 20, 30, 255]);
        let (_tmp, root, path, uid) = stage_file(&png);
        let info = sample_info();

        assert_eq!(
            try_use_window_frame_with_owner(&sample_seen(), true, &root, &path, &info, NOW_NS, uid)
                .err(),
            Some(SkipReason::OffSpace)
        );

        let mut off_screen = sample_seen();
        off_screen.is_on_screen = false;
        assert_eq!(
            try_use_window_frame_with_owner(&off_screen, false, &root, &path, &info, NOW_NS, uid)
                .err(),
            Some(SkipReason::OffScreen)
        );

        let mut neg_layer_seen = sample_seen();
        neg_layer_seen.layer = -1;
        let mut neg_layer_info = sample_info();
        neg_layer_info.window.layer = -1;
        assert_eq!(
            try_use_window_frame_with_owner(
                &neg_layer_seen,
                false,
                &root,
                &path,
                &neg_layer_info,
                NOW_NS,
                uid
            )
            .err(),
            Some(SkipReason::NonNormalLayer)
        );

        // Positive layers (e.g. floating windows) are eligible when matching.
        let mut pos_seen = sample_seen();
        pos_seen.layer = 3;
        let mut pos_info = sample_info();
        pos_info.window.layer = 3;
        assert!(try_use_window_frame_with_owner(
            &pos_seen, false, &root, &path, &pos_info, NOW_NS, uid
        )
        .is_ok());

        for alpha in [0.0, -0.5, f64::NAN, f64::INFINITY] {
            let mut transparent = sample_seen();
            transparent.alpha = alpha;
            assert_eq!(
                try_use_window_frame_with_owner(
                    &transparent,
                    false,
                    &root,
                    &path,
                    &info,
                    NOW_NS,
                    uid
                )
                .err(),
                Some(SkipReason::Transparent),
                "alpha={alpha}"
            );
        }
    }

    #[test]
    fn check_5_size_and_scale_must_agree() {
        let png = encode_rgba_png(8, 6, |_, _| [10, 20, 30, 255]);
        let (_tmp, root, path, uid) = stage_file(&png);
        let seen = sample_seen();

        // Scale within 0.01 passes.
        let mut close_scale = sample_info();
        close_scale.scale = 2.005;
        assert!(try_use_window_frame_with_owner(
            &seen,
            false,
            &root,
            &path,
            &close_scale,
            NOW_NS,
            uid
        )
        .is_ok());

        // Scale off by > 0.01 or non-positive/non-finite fails.
        for bad_scale in [1.0, 2.02, 0.0, -2.0, f64::NAN] {
            let mut info = sample_info();
            info.scale = bad_scale;
            assert_eq!(
                try_use_window_frame_with_owner(&seen, false, &root, &path, &info, NOW_NS, uid)
                    .err(),
                Some(SkipReason::ScaleMismatch),
                "scale={bad_scale}"
            );
        }

        // Declared zero or oversized pixel dimensions fail.
        for (pw, ph) in [(0, 6), (8, 0), (pixels::MAX_DIM + 1, 6)] {
            let mut info = sample_info();
            info.pixel_width = pw;
            info.pixel_height = ph;
            assert_eq!(
                try_use_window_frame_with_owner(&seen, false, &root, &path, &info, NOW_NS, uid)
                    .err(),
                Some(SkipReason::InvalidFrame)
            );
        }

        // PNG header dimensions disagree with declared pixel_width x pixel_height.
        let wrong_png = encode_rgba_png(4, 3, |_, _| [10, 20, 30, 255]);
        let (_tmp2, root2, path2, uid2) = stage_file(&wrong_png);
        assert_eq!(
            try_use_window_frame_with_owner(
                &seen,
                false,
                &root2,
                &path2,
                &sample_info(),
                NOW_NS,
                uid2
            )
            .err(),
            Some(SkipReason::InvalidFrame)
        );

        // Non-PNG bytes fail.
        let (_tmp3, root3, path3, uid3) = stage_file(b"not a png file at all");
        assert_eq!(
            try_use_window_frame_with_owner(
                &seen,
                false,
                &root3,
                &path3,
                &sample_info(),
                NOW_NS,
                uid3
            )
            .err(),
            Some(SkipReason::InvalidFrame)
        );
    }

    #[test]
    fn check_6_freshness_enforces_zero_to_five_seconds() {
        let png = encode_rgba_png(8, 6, |_, _| [10, 20, 30, 255]);
        let (_tmp, root, path, uid) = stage_file(&png);
        let seen = sample_seen();

        // Exact boundaries pass (age 0 and age 5_000 ms).
        for captured in [NOW_NS, NOW_NS - 5_000_000_000] {
            let mut info = sample_info();
            info.captured_uptime_ns = captured;
            assert!(
                try_use_window_frame_with_owner(&seen, false, &root, &path, &info, NOW_NS, uid)
                    .is_ok(),
                "captured={captured}"
            );
        }

        // Future timestamp and 1 ns past 5_000 ms fail.
        for captured in [NOW_NS + 1, NOW_NS - 5_000_000_001] {
            let mut info = sample_info();
            info.captured_uptime_ns = captured;
            assert_eq!(
                try_use_window_frame_with_owner(&seen, false, &root, &path, &info, NOW_NS, uid)
                    .err(),
                Some(SkipReason::Stale),
                "captured={captured}"
            );
        }

        assert!(current_uptime_ns().is_some());
    }

    #[test]
    fn check_7_content_rejects_fully_transparent_png() {
        let blank = encode_rgba_png(8, 6, |_, _| [255, 255, 255, 0]);
        let (_tmp, root, path, uid) = stage_file(&blank);
        assert_eq!(
            try_use_window_frame_with_owner(
                &sample_seen(),
                false,
                &root,
                &path,
                &sample_info(),
                NOW_NS,
                uid,
            )
            .err(),
            Some(SkipReason::Transparent)
        );

        // One faintly visible pixel passes.
        let faint = encode_rgba_png(8, 6, |x, y| {
            if x == 7 && y == 5 {
                [0, 0, 0, 1]
            } else {
                [0; 4]
            }
        });
        let (_tmp2, root2, path2, uid2) = stage_file(&faint);
        assert!(try_use_window_frame_with_owner(
            &sample_seen(),
            false,
            &root2,
            &path2,
            &sample_info(),
            NOW_NS,
            uid2,
        )
        .is_ok());
    }

    #[test]
    fn refused_window_frame_falls_through_to_display_and_native_with_full_deadline() {
        let t0 = Instant::now();
        let deadline = t0 + Duration::from_secs(5);
        let recorder = ShotRecorder::new();

        // 1. Falls through to display frame with exact original deadline.
        let seen = sample_seen();
        let display_raw = RawCapture {
            image: RgbaFrame::from_png(&encode_rgba_png(8, 6, |_, _| [1, 2, 3, 255])).unwrap(),
            native: (8, 6),
        };
        let (read, _) = try_staged_frames(
            Some(()),
            Some(()),
            deadline,
            &recorder,
            |()| Err(SkipReason::Stale),
            |(), d| {
                assert_eq!(d, deadline, "display frame receives full deadline");
                Ok((display_raw, seen.clone(), Default::default()))
            },
        )
        .expect("display fallback succeeded");
        assert!(read.shot.unwrap().composited);
        assert_eq!(read.attempts.len(), 2);
        assert_eq!(read.attempts[0].backend, BACKEND_NAME);
        assert_eq!(read.attempts[0].outcome, AttemptOutcome::Skipped);
        assert_eq!(read.attempts[0].detail.as_deref(), Some("stale"));
        assert_eq!(read.attempts[1].backend, shared_display::BACKEND_NAME);
        assert_eq!(read.attempts[1].outcome, AttemptOutcome::Ok);

        // 2. Falls through to native capture with full budget (minus only
        //    SkyLight reserve handled by `route_after_shared_display`).
        let (win_skip, disp_skip) = match try_staged_frames(
            Some(()),
            None::<()>,
            deadline,
            &recorder,
            |()| Err(SkipReason::InvalidFrame),
            |(), _| unreachable!(),
        ) {
            Ok(_) => panic!("expected staged frames to skip"),
            Err(skips) => skips,
        };
        assert!(win_skip.is_some());
        assert!(disp_skip.is_none());

        let (taken, mut attempts) = route_after_shared_display(
            false,
            true,
            deadline,
            || t0,
            disp_skip,
            |_backend, share_deadline| {
                assert!(share_deadline <= deadline);
                Ok("native")
            },
            &recorder,
        );
        if let Some(skip) = win_skip {
            attempts.insert(0, skip);
        }
        assert_eq!(taken, Some("native"));
        assert_eq!(attempts[0].backend, BACKEND_NAME);
        assert_eq!(attempts[0].outcome, AttemptOutcome::Skipped);
        assert_eq!(attempts[1].outcome, AttemptOutcome::Ok);

        // Also confirm full deadline is forwarded when native fails and falls
        // to the trailing backend.
        let mut last_deadline = None;
        let (taken, _) = route_after_shared_display::<&str>(
            false,
            true,
            deadline,
            || t0,
            None,
            |_backend, share_deadline| {
                last_deadline = Some(share_deadline);
                Err(Miss::error("no frame"))
            },
            &recorder,
        );
        assert_eq!(taken, None);
        assert_eq!(last_deadline, Some(deadline));

        // 3. A `shared_window` skip does not count as a native attempt when
        //    `shared_display` exits with `SkippedBudget` (timeout).
        let refusal = failure(
            42,
            false,
            &[
                skip_attempt(SkipReason::Stale, 2),
                shared_display::skip_attempt(SkipReason::TimedOut, 5_000),
            ],
            Duration::from_secs(5),
        );
        assert_eq!(refusal.fault().unwrap().reason, Some("timed_out"));
    }
}
