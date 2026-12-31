// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Desktop video on Linux. [`record`] paces and encodes; this module only says
//! where each desktop's frames come from:
//!
//! - X11: the root window, with the real pointer drawn on it.
//! - GNOME: stage captures from the attested Shell helper, without a consent
//!   dialog.
//! - Desktops without wlr-screencopy (KDE/KWin): one xdg-desktop-portal
//!   ScreenCast the user grants once. This needs the `portal-capture` feature,
//!   which release builds enable; builds without it report the limitation.
//!
//! wlroots compositors are the exception and record with `wf-recorder`. Our
//! screencopy route leaves the pointer out, and those compositors do not say
//! where it is, so it could not be drawn back in.

use std::cell::Cell;
use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Instant;

use crate::routes::{first_route, Backend, Outcome};
use cua_driver_core::image_utils::RgbaFrame;
use cua_driver_core::video::ffmpeg::{record, Recorder};
use cua_driver_core::video::{VideoBackend, VideoMetadata};
use x11rb::connection::Connection as _;
use x11rb::protocol::xfixes::{ConnectionExt as _, GetCursorImageReply};

type Video = anyhow::Result<Box<dyn VideoBackend>>;

const X11_FPS: u32 = 30;
/// Each GNOME frame is a PNG that Shell encodes on its own main thread.
const GNOME_FPS: u32 = 5;

/// The [`cua_driver_core::video::StartVideo`] of this platform. The desktop is
/// read here, not at registration: a nested session can start in between.
pub(crate) fn start(output_path: &Path) -> Video {
    if !crate::wayland::is_wayland() {
        return record(output_path, X11_FPS, x11_desktop()?);
    }
    let output_count = Cell::new(None);
    let routes = video_routes(|| {
        let (screencopy, outputs) = crate::wayland::probe_video_registry().ok()?;
        output_count.set(Some(outputs));
        Some(screencopy)
    });
    first_route("video capture", routes, |backend| match backend {
        Backend::Gnome => {
            use crate::wayland::shell_helper::trusted_screenshot_display;
            let Some(first) = trusted_screenshot_display() else {
                return Outcome::NotApplicable;
            };
            let mut first = Some(first);
            record(output_path, GNOME_FPS, move || {
                first
                    .take()
                    .or_else(trusted_screenshot_display)
                    .ok_or_else(|| anyhow::anyhow!("trusted GNOME compositor capture stopped"))
            })
            .into()
        }
        Backend::Wlr => WfRecorder::start(output_path, output_count.get()).into(),
        Backend::Portal => record_portal(output_path).into(),
        _ => Outcome::NotApplicable,
    })
}

/// Only a confirmed absence of wlr-screencopy warrants a portal consent
/// dialog. Skip even the registry probe when Shell supplies trusted frames.
fn video_routes(probe: impl FnOnce() -> Option<bool>) -> impl Iterator<Item = &'static Backend> {
    std::iter::once(&Backend::Gnome).chain(std::iter::once_with(move || {
        if probe() == Some(false) {
            &Backend::Portal
        } else {
            &Backend::Wlr
        }
    }))
}

/// The X11 root window with the pointer on it. `CUA_DRIVER_RS_DRAW_SYSTEM_CURSOR=0`
/// leaves the pointer out: when the agent cursor is the actor, the real one is
/// only noise.
fn x11_desktop() -> anyhow::Result<impl FnMut() -> anyhow::Result<RgbaFrame> + Send> {
    let (conn, screen) = x11rb::connect(None)
        .map_err(|error| anyhow::anyhow!("{error}{}", crate::no_display_hint()))?;
    let root = conn.setup().roots[screen].root;
    // XFixes serves the pointer only to clients that asked for its version. A
    // server without it still records.
    let draw = std::env::var("CUA_DRIVER_RS_DRAW_SYSTEM_CURSOR").as_deref() != Ok("0")
        && conn
            .xfixes_query_version(5, 0)
            .is_ok_and(|version| version.reply().is_ok());
    Ok(move || {
        let mut frame = crate::capture::screenshot_root(root)?.0;
        if draw {
            if let Ok(pointer) = conn.xfixes_get_cursor_image()?.reply() {
                draw_pointer(&mut frame, &pointer);
            }
        }
        Ok(frame)
    })
}

/// Blend the X server's premultiplied ARGB pointer over `frame`.
fn draw_pointer(frame: &mut RgbaFrame, pointer: &GetCursorImageReply) {
    let left = i64::from(pointer.x) - i64::from(pointer.xhot);
    let top = i64::from(pointer.y) - i64::from(pointer.yhot);
    let (width, height) = (i64::from(frame.width), i64::from(frame.height));
    for (at, argb) in (0i64..).zip(&pointer.cursor_image) {
        let x = left + at % i64::from(pointer.width);
        let y = top + at / i64::from(pointer.width);
        if !(0..width).contains(&x) || !(0..height).contains(&y) {
            continue;
        }
        let [alpha, mut ink @ ..] = argb.to_be_bytes();
        if matches!(
            frame.format,
            cua_driver_core::image_utils::PixelFormat::Bgra8
                | cua_driver_core::image_utils::PixelFormat::Bgrx8
        ) {
            ink.swap(0, 2);
        }
        let start = (y * width + x) as usize * 4;
        for (under, ink) in frame.pixels[start..start + 3].iter_mut().zip(ink) {
            let through = u16::from(*under) * u16::from(255 - alpha) / 255;
            *under = ink.saturating_add(through as u8);
        }
    }
}

fn select_wf_recorder_output(
    env_override: Option<OsString>,
    output_count: Option<usize>,
    compositor_output: impl FnOnce() -> Option<String>,
    wl_output: impl FnOnce() -> Option<String>,
) -> Option<OsString> {
    if let Some(output) =
        env_override.filter(|v| !v.is_empty() && v.to_str().is_none_or(|s| !s.trim().is_empty()))
    {
        return Some(output);
    }
    if output_count == Some(1) {
        return None;
    }
    compositor_output()
        .filter(|name| !name.trim().is_empty())
        .or_else(|| wl_output().filter(|name| !name.trim().is_empty()))
        .map(OsString::from)
}

fn configure_wf_recorder_command(
    command: &mut Command,
    output_path: &Path,
    output_name: Option<&OsStr>,
) {
    command
        .arg("-f")
        .arg(output_path)
        .args(["--no-damage", "-c", "libx264", "-x", "yuv420p"])
        .stdin(Stdio::null());
    if let Some(output) = output_name {
        command.arg("-o").arg(output);
    }
}

struct WfRecorder {
    recorder: Recorder,
    output_path: std::path::PathBuf,
    started_at: Instant,
}

impl WfRecorder {
    fn start(output_path: &Path, output_count: Option<usize>) -> Video {
        Self::start_with(output_path, OsStr::new("wf-recorder"), || {
            select_wf_recorder_output(
                std::env::var_os("CUA_WAYLAND_RECORDING_OUTPUT"),
                output_count,
                crate::wayland::compositor::preferred_output,
                crate::wayland::logical_layout::preferred_output_name,
            )
        })
    }

    fn start_with(
        output_path: &Path,
        program: &OsStr,
        resolve_output: impl FnOnce() -> Option<OsString>,
    ) -> Video {
        let selected_output = resolve_output();
        let mut command = Command::new(program);
        configure_wf_recorder_command(&mut command, output_path, selected_output.as_deref());
        let started_at = Instant::now();
        let mut recorder = Recorder::spawn("wf-recorder", &mut command)?;
        recorder.probe()?;
        Ok(Box::new(Self {
            recorder,
            output_path: output_path.to_path_buf(),
            started_at,
        }))
    }
}

impl VideoBackend for WfRecorder {
    fn started_at(&self) -> Option<Instant> {
        Some(self.started_at)
    }

    fn stop(self: Box<Self>) -> anyhow::Result<VideoMetadata> {
        let elapsed = self.started_at.elapsed();
        // SAFETY: plain libc call on a child this backend has not reaped.
        unsafe { libc::kill(self.recorder.id() as i32, libc::SIGINT) };
        self.recorder.finish()?;
        Ok(VideoMetadata {
            path: self.output_path,
            duration_ms: elapsed.as_millis() as u64,
            finalized: true,
        })
    }
}

#[cfg(not(feature = "portal-capture"))]
fn record_portal(_output_path: &Path) -> Video {
    anyhow::bail!(
        "this compositor does not expose wlr-screencopy, and this cua-driver build was compiled \
         without the `portal-capture` feature, so xdg-desktop-portal ScreenCast video is \
         unavailable. Use a release build, or one with `--features portal-capture`, \
         to record on KDE/KWin and other portal-only compositors."
    )
}

/// The cast opens with the first frame, so a host without ffmpeg never shows
/// the consent dialog.
#[cfg(feature = "portal-capture")]
fn record_portal(output_path: &Path) -> Video {
    let mut cast = None;
    record(output_path, portal::FPS, move || {
        let cast = match &cast {
            Some(cast) => cast,
            None => cast.insert(portal::Cast::open()?),
        };
        cast.latest()
    })
}

/// A portal ScreenCast as a source of frames. PipeWire delivers one only when
/// the screen changes, on its own thread; the recorder asks for the latest at
/// its own pace.
#[cfg(feature = "portal-capture")]
mod portal {
    use crate::wayland::portal_screencast::{
        capture_monitor, Frame, FrameFlow, FrameSink, RawFormat, StreamOptions,
    };
    use cua_driver_core::image_utils::{PixelFormat, RgbaFrame};
    use std::sync::{Arc, Condvar, Mutex, PoisonError};
    use std::thread::JoinHandle;

    pub(super) const FPS: u32 = 10;

    #[derive(Default)]
    pub(super) struct Shared {
        state: Mutex<State>,
        changed: Condvar,
    }

    #[derive(Default)]
    struct State {
        latest: Option<Raw>,
        /// Why the cast is over.
        ended: Option<String>,
        stop: bool,
    }

    /// A frame as PipeWire sent it. A busy screen sends far more of them than
    /// the recorder takes, so only the ones it takes are converted.
    struct Raw {
        width: u32,
        height: u32,
        format: RawFormat,
        pixels: Vec<u8>,
    }

    impl Shared {
        fn update(&self, change: impl FnOnce(&mut State)) {
            change(&mut self.state.lock().unwrap_or_else(PoisonError::into_inner));
            self.changed.notify_all();
        }

        pub(super) fn end(&self, why: String) {
            self.update(|state| state.ended = Some(why));
        }

        /// The newest frame, waiting for the first. A cast that is over has
        /// none: its last frame would pass for a live desktop.
        pub(super) fn latest(&self) -> anyhow::Result<RgbaFrame> {
            let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let state = self
                .changed
                .wait_while(state, |s| s.latest.is_none() && s.ended.is_none())
                .unwrap_or_else(PoisonError::into_inner);
            let (width, height, format, pixels) = match (&state.ended, &state.latest) {
                (None, Some(raw)) => (raw.width, raw.height, raw.format, raw.pixels.clone()),
                (ended, _) => anyhow::bail!("{}", ended.as_deref().unwrap_or("no frame")),
            };
            drop(state);
            let format = match format {
                RawFormat::Bgrx => PixelFormat::Bgrx8,
                RawFormat::Bgra => PixelFormat::Bgra8,
                RawFormat::Rgba => PixelFormat::Rgba8,
                RawFormat::Rgbx => PixelFormat::Rgbx8,
            };
            Ok(RgbaFrame {
                width,
                height,
                format,
                pixels,
            })
        }
    }

    pub(super) struct Cast {
        shared: Arc<Shared>,
        stream: Option<JoinHandle<()>>,
    }

    impl Cast {
        pub(super) fn open() -> anyhow::Result<Self> {
            // Before the consent dialog, so a host without PipeWire never asks.
            crate::wayland::libpipewire::libpipewire()?;
            let shared = Arc::new(Shared::default());
            let sink = Sink(shared.clone());
            // Consent, the calls around it and the first frame each have their
            // own deadline in `capture_monitor`.
            let stream = std::thread::spawn(move || {
                let cast = sink.0.clone();
                let ended = match capture_monitor(StreamOptions::default(), sink) {
                    Ok(_) => "portal ScreenCast ended".to_owned(),
                    Err(error) => format!("{error:#}"),
                };
                cast.end(ended);
            });
            Ok(Self {
                shared,
                stream: Some(stream),
            })
        }

        pub(super) fn latest(&self) -> anyhow::Result<RgbaFrame> {
            self.shared.latest()
        }
    }

    impl Drop for Cast {
        fn drop(&mut self) {
            self.shared.update(|state| state.stop = true);
            if let Some(stream) = self.stream.take() {
                let _ = stream.join();
            }
        }
    }

    pub(super) struct Sink(pub(super) Arc<Shared>);

    impl FrameSink for Sink {
        fn frame(&mut self, frame: Frame<'_>) -> anyhow::Result<FrameFlow> {
            self.0.update(|state| {
                let mut pixels = state.latest.take().map_or_else(Vec::new, |raw| raw.pixels);
                frame.pack_rows(&mut pixels);
                state.latest = Some(Raw {
                    width: frame.width(),
                    height: frame.height(),
                    format: frame.format(),
                    pixels,
                });
            });
            Ok(FrameFlow::Continue)
        }

        fn tick(&mut self) -> anyhow::Result<FrameFlow> {
            let state = self.0.state.lock().unwrap_or_else(PoisonError::into_inner);
            Ok(if state.stop {
                FrameFlow::Stop
            } else {
                FrameFlow::Continue
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trusted_gnome_frames_take_precedence_over_every_probe_result() {
        let routes = video_routes(|| panic!("unnecessary probe"));
        assert_eq!(
            first_route("video", routes, Outcome::Done).unwrap(),
            Backend::Gnome
        );
    }

    #[test]
    fn compositors_without_wlr_screencopy_route_to_the_portal() {
        assert!(video_routes(|| Some(false))
            .copied()
            .eq([Backend::Gnome, Backend::Portal]));
    }

    #[test]
    fn wlr_screencopy_and_unprobeable_registries_keep_wf_recorder() {
        for probe in [Some(true), None] {
            assert!(video_routes(|| probe)
                .copied()
                .eq([Backend::Gnome, Backend::Wlr]));
        }
    }

    #[test]
    fn explicit_recording_output_override_wins_over_auto_selection() {
        for count in [None, Some(1), Some(2)] {
            let selected = select_wf_recorder_output(
                Some(OsString::from("HDMI-A-1")),
                count,
                || panic!("compositor probe must not run when env override is set"),
                || panic!("wl_output probe must not run when env override is set"),
            );
            assert_eq!(selected, Some(OsString::from("HDMI-A-1")));
        }
    }

    #[test]
    fn confirmed_single_output_skips_auto_selection_probes() {
        let selected = select_wf_recorder_output(
            None,
            Some(1),
            || panic!("compositor probe must not run on a confirmed single output"),
            || panic!("wl_output probe must not run on a confirmed single output"),
        );
        assert_eq!(selected, None);
    }

    #[test]
    fn empty_or_whitespace_recording_output_override_falls_back_to_auto_selection() {
        for unset_like in [None, Some(OsString::from("")), Some(OsString::from("   "))] {
            let selected = select_wf_recorder_output(
                unset_like,
                Some(2),
                || Some("DP-2".to_owned()),
                || Some("DP-1".to_owned()),
            );
            assert_eq!(selected, Some(OsString::from("DP-2")));
        }
    }

    #[test]
    fn auto_selection_falls_back_to_wl_output_when_compositor_ipc_returns_none() {
        let selected = select_wf_recorder_output(
            None,
            None,
            || Some("   ".to_owned()),
            || Some("HEADLESS-1".to_owned()),
        );
        assert_eq!(selected, Some(OsString::from("HEADLESS-1")));

        let none = select_wf_recorder_output(None, Some(2), || None, || None);
        assert_eq!(none, None);
    }

    #[test]
    fn wf_recorder_command_passes_output_flag_only_when_resolved() {
        let mut with_output = Command::new("wf-recorder");
        configure_wf_recorder_command(
            &mut with_output,
            Path::new("/tmp/out.mp4"),
            Some(OsStr::new("DP-1")),
        );
        let args: Vec<String> = with_output
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            vec![
                "-f",
                "/tmp/out.mp4",
                "--no-damage",
                "-c",
                "libx264",
                "-x",
                "yuv420p",
                "-o",
                "DP-1",
            ]
        );

        let mut without_output = Command::new("wf-recorder");
        configure_wf_recorder_command(&mut without_output, Path::new("/tmp/out.mp4"), None);
        let args: Vec<String> = without_output
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert!(!args.iter().any(|arg| arg == "-o"), "{args:?}");
    }

    #[test]
    fn wf_recorder_duration_excludes_output_discovery_delay() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("fake-wf-recorder");
        let args_log = dir.path().join("args.txt");
        let output_path = dir.path().join("recording.mp4");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\ntrap 'kill $child 2>/dev/null; exit 0' INT\nsleep 10 &\nchild=$!\nwait $child\n",
                args_log.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();

        let before_discovery = Instant::now();
        let mut after_discovery = None;
        let video = WfRecorder::start_with(&output_path, script.as_os_str(), || {
            std::thread::sleep(std::time::Duration::from_millis(400));
            after_discovery = Some(Instant::now());
            Some(OsString::from("DP-2"))
        })
        .unwrap();
        let after = after_discovery.unwrap();
        let reported_start = video
            .started_at()
            .expect("WfRecorder must expose its post-discovery start instant");
        assert!(
            reported_start >= after,
            "WfRecorder::started_at must not precede output discovery completion"
        );
        let metadata = video.stop().unwrap();
        let total_ms = before_discovery.elapsed().as_millis() as u64;
        let recorder_window_ms = after.elapsed().as_millis() as u64;

        assert!(
            metadata.duration_ms <= recorder_window_ms + 50,
            "duration_ms={} exceeded post-discovery window {}ms",
            metadata.duration_ms,
            recorder_window_ms
        );
        assert!(
            metadata.duration_ms + 250 <= total_ms,
            "duration_ms={} appears to include discovery delay (total={}ms)",
            metadata.duration_ms,
            total_ms
        );
        let recorded_args = std::fs::read_to_string(&args_log).unwrap();
        assert!(recorded_args.contains("-o\nDP-2\n"), "{recorded_args:?}");
    }

    #[cfg(not(feature = "portal-capture"))]
    #[test]
    fn portal_route_without_the_feature_names_the_build_flag() {
        let error = record_portal(Path::new("/nonexistent/recording.mp4"))
            .err()
            .expect("portal video must be refused without portal-capture");
        let message = error.to_string();
        assert!(message.contains("portal-capture"), "{message}");
        assert!(message.contains("wlr-screencopy"), "{message}");
    }

    #[test]
    fn the_pointer_is_blended_at_its_hotspot_and_clipped_to_the_desktop() {
        let mut frame = RgbaFrame {
            width: 2,
            height: 2,
            format: Default::default(),
            pixels: vec![100; 16],
        };
        let pointer = GetCursorImageReply {
            // The hotspot is on the desktop's top-left pixel, so the pointer's
            // first row and column are off screen.
            xhot: 1,
            yhot: 1,
            width: 3,
            height: 2,
            cursor_image: vec![
                0xffff_ffff,
                0xffff_ffff,
                0xffff_ffff,
                0xffff_ffff,
                0xff0a_141e, // opaque
                0x8010_2030, // half transparent, premultiplied
            ],
            ..Default::default()
        };
        draw_pointer(&mut frame, &pointer);
        assert_eq!(
            frame.pixels,
            [
                [10, 20, 30, 100],
                [16 + 49, 32 + 49, 48 + 49, 100],
                [100; 4],
                [100; 4]
            ]
            .concat()
        );
    }

    #[cfg(feature = "portal-capture")]
    #[test]
    fn portal_frames_distinguish_alpha_from_padding_until_the_cast_ends() {
        use crate::wayland::portal_screencast::{Frame, FrameSink as _};
        use crate::wayland::spa_pod::VideoFormat;
        use cua_driver_core::image_utils::PixelFormat;

        let shared = std::sync::Arc::new(portal::Shared::default());
        let mut sink = portal::Sink(shared.clone());
        // Two pixels with different fourth bytes, followed by row padding.
        let bgr = [3, 2, 1, 73, 6, 5, 4, 0, 9, 9, 9, 9];
        let rgb = [1, 2, 3, 73, 4, 5, 6, 0, 9, 9, 9, 9];
        let opaque = [1, 2, 3, 255, 4, 5, 6, 255];
        let alpha = [1, 2, 3, 73, 4, 5, 6, 0];
        for (format, pixels, layout, expected) in [
            (VideoFormat::BGRX, bgr, PixelFormat::Bgrx8, opaque),
            (VideoFormat::BGRA, bgr, PixelFormat::Bgra8, alpha),
            (VideoFormat::RGBX, rgb, PixelFormat::Rgbx8, opaque),
            (VideoFormat::RGBA, rgb, PixelFormat::Rgba8, alpha),
        ] {
            sink.frame(Frame::new(2, 1, 12, format, &pixels).unwrap())
                .unwrap();
            let frame = shared.latest().unwrap();
            assert_eq!(frame.dimensions().unwrap(), (2, 1));
            assert_eq!(frame.format, layout, "{format:?}");
            assert_eq!(frame.pixels, pixels[..8], "{format:?}");
            assert_eq!(frame.into_rgba_bytes(), expected, "{format:?}");
        }
        shared.end("the user stopped sharing".to_owned());
        let error = shared.latest().unwrap_err();
        assert_eq!(error.to_string(), "the user stopped sharing");
    }

    /// Records the real X11 desktop and compares it with what is on it.
    #[test]
    #[ignore = "requires a live X11 server (Xvfb) and ffmpeg"]
    fn live_x11_video_shows_the_desktop_with_its_pointer() {
        use x11rb::protocol::xproto::{ConnectionExt as _, CreateWindowAux, WindowClass};
        use x11rb::wrapper::ConnectionExt as _;

        let (conn, screen) = x11rb::connect(None).expect("connect");
        let screen = conn.setup().roots[screen].clone();
        let window = conn.generate_id().unwrap();
        let white = CreateWindowAux::new()
            .override_redirect(1)
            .background_pixel(screen.white_pixel);
        conn.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            window,
            screen.root,
            100,
            100,
            200,
            200,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &white,
        )
        .unwrap();
        conn.map_window(window).unwrap();
        conn.warp_pointer(x11rb::NONE, screen.root, 0, 0, 0, 0, 200, 200)
            .unwrap();
        conn.sync().unwrap();

        // How many of the window's pixels something was drawn over.
        let covered = |frame: &RgbaFrame| {
            let stride = frame.width as usize * 4;
            let rows = frame.pixels.chunks_exact(stride).skip(100).take(200);
            rows.flat_map(|row| row[400..1200].chunks_exact(4))
                .filter(|pixel| pixel[0] < 128)
                .count()
        };
        let capture = || {
            let mut desktop = x11_desktop().unwrap();
            desktop().unwrap()
        };
        let pointer = covered(&capture());
        assert!((10..2000).contains(&pointer), "{pointer} pointer pixels");
        std::env::set_var("CUA_DRIVER_RS_DRAW_SYSTEM_CURSOR", "0");
        assert_eq!(covered(&capture()), 0);
        std::env::remove_var("CUA_DRIVER_RS_DRAW_SYSTEM_CURSOR");

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("recording.mp4");
        let video = record(&path, X11_FPS, x11_desktop().unwrap()).unwrap();
        std::thread::sleep(std::time::Duration::from_secs(1));
        assert!(video.stop().unwrap().duration_ms >= 2000);
        let decoded = Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(&path)
            .args(["-f", "rawvideo", "-pix_fmt", "rgba", "-"])
            .output()
            .unwrap();
        assert!(decoded.status.success(), "{decoded:?}");
        let (width, height) = (screen.width_in_pixels, screen.height_in_pixels);
        let size = usize::from(width) * usize::from(height) * 4;
        let frames: Vec<_> = decoded.stdout.chunks_exact(size).collect();
        assert!(frames.len() >= 45, "{} frames in 2 s", frames.len());
        let last = RgbaFrame {
            width: width.into(),
            height: height.into(),
            format: Default::default(),
            pixels: frames[frames.len() - 1].to_vec(),
        };
        let drawn = covered(&last);
        assert!((10..2000).contains(&drawn), "{drawn} pointer pixels");
    }
}
