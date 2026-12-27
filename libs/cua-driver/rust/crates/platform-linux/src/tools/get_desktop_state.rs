// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use cua_driver_core::image_utils::ScreenshotEncoding;
use cua_driver_core::os_backend::{Answer, DesktopImage, Display, Monitors, Refusal};
use cursor_overlay::capture_exclusion::{AgentOverlayCapture, ResidualCheck};
use serde_json::{json, Value};

use super::impl_::{
    normalize_desktop_capture_for_action_frame, window_record_json, x11_screen_size,
};

fn capture_display(
    max_image_dimension: Option<u32>,
    encoding: ScreenshotEncoding,
) -> anyhow::Result<DesktopImage> {
    use crate::routes::Backend;
    let layout = crate::wayland::desktop_layout()?;
    let ((image, coverage), overlay_capture) =
        cursor_overlay::capture_exclusion::capture_excluding_overlays(
            &crate::overlay_capture::OverlayExcluder,
            |_| {
                let capture = match &layout {
                    Some(plan) if plan.composite => (
                        plan.backend.compose_display(&plan.frame)?,
                        crate::capture::DisplayCoverage::Screen,
                    ),
                    _ => crate::desktop::desktop().capture_display()?,
                };
                Ok::<_, anyhow::Error>((capture, ResidualCheck::Clean))
            },
        )?;
    let overlay_capture = overlay_report(coverage, overlay_capture);

    // A generic Wayland output without a logical layout uses native pixels.
    let (screen_w, screen_h) = match &layout {
        Some(plan) => (plan.frame.width, plan.frame.height),
        None if crate::wayland::is_wayland() => image.dimensions()?,
        None => x11_screen_size()?,
    };
    let (bytes, shot_w, shot_h, mut scale_factor) = normalize_desktop_capture_for_action_frame(
        image,
        screen_w,
        screen_h,
        max_image_dimension.unwrap_or_default(),
        encoding,
    )?;
    // Recheck the lock before returning pixels so display-only reads, JPEGs
    // (which skip publishing), and `screenshot_out_file` writes (which run
    // before publishing) cannot deliver a frame across a lock transition.
    crate::interaction::admit_lock(cua_driver_core::screen_lock::LockScope::Capture, None)?;
    // Which pid owns which window is what the agent needs before its
    // first click; without it the first action guesses `pid: 1`.
    let mut windows = crate::wayland::list_windows_dispatch(None);
    windows.retain(|w| w.is_on_screen && w.pid.is_some_and(crate::proc_fs::is_process_live));
    if let Some(plan) = &layout {
        let current = crate::wayland::desktop_layout()?;
        anyhow::ensure!(
            current
                .as_ref()
                .is_some_and(|live| live.backend == plan.backend && live.frame == plan.frame),
            "the {:?} output layout changed during get_desktop_state; call it again",
            plan.backend,
        );
        plan.frame.rebase_windows(&mut windows);
        if matches!(plan.backend, Backend::KWin | Backend::Gnome) {
            scale_factor = plan.frame.scale;
        }
    }

    let frame_scale = f64::from(screen_w) / f64::from(shot_w.max(1));
    let mut extra = json!({"windows": windows.iter().map(window_record_json).collect::<Vec<_>>()});
    let mut note = String::new();
    if let Some(distorted) = layout.and_then(|plan| plan.distorted) {
        note.push_str(&distorted.note());
        extra["distorted_outputs"] = json!(distorted.outputs);
    }
    report_coverage(coverage, &mut note, &mut extra);
    Ok(DesktopImage {
        bytes,
        encoding,
        size: (shot_w, shot_h),
        original: (screen_w, screen_h),
        screen: (screen_w, screen_h),
        scale: scale_factor,
        overlay: overlay_capture,
        extra,
        note,
        windows: desktop_window_lines(&windows, frame_scale),
    })
}
impl super::backend::Native {
    pub(super) fn capture_desktop(
        &self,
        _session: Option<&str>,
        cap: Option<u32>,
        encoding: ScreenshotEncoding,
    ) -> Result<DesktopImage, Refusal> {
        capture_display(cap, encoding).map_err(|e| Refusal::failed(format!("Capture error: {e}")))
    }
}

/// What happened to the agent cursor in a capture whose route may have left the
/// overlay out by itself, where the driver could not.
fn overlay_report(
    coverage: crate::capture::DisplayCoverage,
    report: AgentOverlayCapture,
) -> AgentOverlayCapture {
    if coverage == crate::capture::DisplayCoverage::ScreenWithoutOwnWindows && !report.is_clean() {
        AgentOverlayCapture::excluded(crate::overlay_capture::KWIN_METHOD)
    } else {
        report
    }
}

/// Name a partial desktop capture in the summary and the structured result.
fn report_coverage(
    coverage: crate::capture::DisplayCoverage,
    frame_note: &mut String,
    structured: &mut Value,
) {
    if coverage != crate::capture::DisplayCoverage::X11WindowsOnly {
        return;
    }
    frame_note.push_str("; this frame has ");
    frame_note.push_str(crate::capture_action_frame::X11_WINDOWS_ONLY_NOTE);
    structured["capture_coverage"] = json!(coverage.wire_name());
}

/// Text block naming every visible window with the `pid` / `window_id` pair
/// that every other tool takes, so the model's first action targets a real
/// process instead of guessing.
fn desktop_window_lines(windows: &[crate::x11::WindowInfo], frame_scale: f64) -> String {
    let px = |v: i32| (f64::from(v) / frame_scale).round() as i32;
    let sz = |v: u32| (f64::from(v) / frame_scale).round() as u32;
    if windows.is_empty() {
        return "\nVisible windows: none (use list_windows / launch_app).".to_owned();
    }
    let mut out =
        String::from("\nVisible windows (use these pid + window_id values in every tool call):");
    for w in windows {
        let title = if w.title.is_empty() {
            "(no title)".to_owned()
        } else {
            format!("\"{}\"", w.title)
        };
        out.push_str(&format!(
            "\n- pid={} window_id={} {} {}x{} at ({},{}){}",
            w.pid.map(|p| p.to_string()).unwrap_or_else(|| "?".into()),
            w.xid,
            title,
            sz(w.width),
            sz(w.height),
            px(w.x),
            px(w.y),
            if w.app_name.is_empty() {
                String::new()
            } else {
                format!(" app={}", w.app_name)
            }
        ));
    }
    out.push_str("\n→ get_window_state(pid, window_id) lists clickable elements; click/type_text take the same pid (+ window_id for x,y).");
    out
}

pub(super) async fn display_metadata() -> Result<Display, Refusal> {
    tokio::task::spawn_blocking(|| {
        if let Some((frame, outputs)) = crate::wayland::screen_report()? {
            return Ok(Display {
                width: frame.width.into(),
                height: frame.height.into(),
                unit: "points",
                scale: frame.scale,
                monitors: Some(Monitors {
                    origin: (frame.x, frame.y),
                    outputs,
                }),
            });
        }
        // X11 reports pixel dimensions; scale factor on X11 is not
        // well-defined per-monitor, so report 1.0 (matches DPI-unaware
        // assumption). Other Wayland compositors retain their existing
        // limitation; do not infer native metadata support there.
        let (width, height) = x11_screen_size()?;
        Ok(Display {
            width: width.into(),
            height: height.into(),
            unit: "points",
            scale: 1.0,
            monitors: None,
        })
    })
    .await
    .map_err(Refusal::task)?
}

pub(super) async fn pointer_metadata() -> Result<Answer, Refusal> {
    use crate::routes::CursorReadout::{Compositor, Unsupported, X11};
    let read = tokio::task::spawn_blocking(|| crate::desktop::desktop().cursor_position())
        .await
        .map_err(Refusal::task)??;
    let (x, y, said, source) = match read {
        Compositor(x, y) => (x, y, " in the desktop frame", "compositor"),
        X11(x, y) => (x, y, "", "x11"),
        Unsupported {
            last_synthetic: Some((x, y)),
        } => (
            x,
            y,
            " (synthetic — last pointer move in this process)",
            "synthetic",
        ),
        Unsupported {
            last_synthetic: None,
        } => {
            return Ok(Answer::new(
                "Cursor position unknown on Wayland — no pointer move has been issued in this process yet.",
                json!({ "source": "synthetic", "available": false }),
            ))
        }
    };
    Ok(Answer::new(
        format!("✅ Cursor at ({x}, {y}){said}"),
        json!({ "x": x, "y": y, "source": source }),
    ))
}

#[cfg(test)]
mod background_budget_tests {
    use super::*;

    #[test]
    fn desktop_window_lines_expose_pid_and_window_id() {
        let windows = vec![crate::x11::WindowInfo {
            xid: 0x2e00003,
            pid: Some(4321),
            app_name: "libreoffice".into(),
            title: "Untitled 1 - LibreOffice Calc".into(),
            is_on_screen: true,
            z_index: None,
            x: 0,
            y: 27,
            width: 1920,
            height: 1053,
        }];
        let text = desktop_window_lines(&windows, 1.0);
        assert!(text.contains("pid=4321 window_id=48234499"));
        assert!(text.contains("LibreOffice Calc"));
        assert!(text.contains("app=libreoffice"));
        assert!(text.contains("get_window_state(pid, window_id)"));
        assert!(desktop_window_lines(&[], 1.0).contains("none"));
        // A downsized desktop screenshot reports window rects in ITS pixels.
        let scaled = desktop_window_lines(&windows, 1.5);
        assert!(scaled.contains("1280x702 at (0,18)"), "{scaled}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::DisplayCoverage;

    #[test]
    fn only_a_frame_of_x11_windows_is_reported_as_partial() {
        let mut note = String::new();
        let mut structured = json!({});
        for whole in [
            DisplayCoverage::Screen,
            DisplayCoverage::ScreenWithoutOwnWindows,
        ] {
            report_coverage(whole, &mut note, &mut structured);
        }
        assert_eq!(note, "");
        assert_eq!(structured, json!({}));

        report_coverage(DisplayCoverage::X11WindowsOnly, &mut note, &mut structured);
        assert!(
            note.starts_with("; this frame has X11 windows only")
                && note.contains("native Wayland windows are missing"),
            "{note}"
        );
        assert_eq!(structured["capture_coverage"], "x11_windows_only");
    }

    #[test]
    fn a_capture_without_the_drivers_windows_is_reported_as_free_of_the_overlay() {
        let shown = || AgentOverlayCapture::not_excluded("drawn by the compositor");
        let clean = DisplayCoverage::ScreenWithoutOwnWindows;
        assert_eq!(
            overlay_report(clean, shown()),
            AgentOverlayCapture::excluded("kwin_hide_caller_windows")
        );
        assert_eq!(overlay_report(DisplayCoverage::Screen, shown()), shown());
        // No overlay ran, so nothing was left out.
        let absent = AgentOverlayCapture::not_present;
        assert_eq!(overlay_report(clean, absent()), absent());
    }
}
