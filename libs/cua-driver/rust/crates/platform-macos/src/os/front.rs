// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The native steps of an activation, for
//! [`bring_window`](cua_driver_core::os_backend::bring_window) and its kin.

use crate::{
    ax::bindings::{raise_exact_window_of_pid, scan_dock_windows, DockWindow},
    input::skylight,
    tools::process_exists,
    windows::{
        is_description_indicator_shaped, overlap_area, WindowBounds, WindowDescription, WindowInfo,
    },
};
use core_graphics::display::CGDisplay;
use cua_driver_core::{
    desktop_state::{desktop, spawn_blocking},
    os_backend::{
        borrow_window, bring_app, bring_window, ActivateFault, ActivateWindow, Activation,
        AppFront, DockScan, FrontView, OffScreenWindow, Refusal, Requested, WindowTarget,
    },
    tool::DesktopLease,
};
use objc2::rc::Retained;
use objc2_app_kit::{NSApplicationActivationOptions, NSRunningApplication};
use std::time::{Duration, Instant};

/// How long AppKit may lag the kernel before a live pid counts as not an
/// application. On the macOS E2E guest the lookup missed a live, frontmost
/// app for under 200 ms; the bound leaves room for a loaded machine.
const APP_LOOKUP_GRACE: Duration = Duration::from_secs(1);
const APP_LOOKUP_POLL: Duration = Duration::from_millis(20);

pub(crate) async fn acquire(target: &ActivateWindow) -> Result<Activation, Refusal> {
    let (pid, window) = (target.pid, target.window_id);
    // The worker keeps the desktop lease, so a cancelled call cannot hand the
    // lane on early.
    let lease = DesktopLease::current();
    spawn_blocking(move || {
        let _lease = lease;
        activate(pid, window)
    })
    .await
    .map_err(Refusal::task)?
    .map_err(|fault| target.refused(fault))
}

/// Blocking.
fn activate(pid: u32, window: Option<u64>) -> Result<Activation, ActivateFault> {
    let mut app = App::running(pid as i32)?;
    let Some(window) = window else {
        return Ok(Activation::MacApp(bring_app(&mut app)));
    };
    let seen = u32::try_from(window)
        .ok()
        .and_then(crate::windows::describe_window)
        .ok_or(ActivateFault::WindowNotFound)?;
    if seen.pid as u32 != pid {
        return Err(ActivateFault::WindowOwnedBy(seen.pid as u32));
    }
    if seen.layer != 0 {
        return Err(ActivateFault::NotOrdinary(seen.layer));
    }
    let target = WindowTarget::new(pid, window);
    Ok(Activation::MacWindow(bring_window(&mut app, target)))
}

/// Take the front for one action, and say whether the window was seen there.
/// A SkyLight front alone does not make the app active for AppKit, so a window
/// that typing opens (Chrome's omnibox suggestions) would hand the front back
/// to the previous app in the middle of a string. Blocking.
pub(crate) fn borrow(pid: i32, window: u32) -> bool {
    App::running(pid)
        .is_ok_and(|mut app| borrow_window(&mut app, WindowTarget::new(pid as u32, window.into())))
}

/// Ask `pid` to take the activation back after [`borrow`]. Only the app's own
/// key window comes forward. Best effort: macOS may refuse an activation that
/// a background process requests.
pub(crate) fn give_back(pid: i32) {
    if let Ok(app) = App::running(pid) {
        app.activate(NSApplicationActivationOptions::empty());
    }
}

struct App {
    pid: i32,
    native: Retained<NSRunningApplication>,
    /// The window last asked about the Dock.
    docked: Option<(u64, DockWindow)>,
}

impl App {
    fn running(pid: i32) -> Result<Self, ActivateFault> {
        Ok(Self {
            pid,
            native: running_application(pid)?,
            docked: None,
        })
    }

    fn activate(&self, options: NSApplicationActivationOptions) -> bool {
        skylight::invalidate_primed_key_windows();
        let accepted = unsafe { self.native.activateWithOptions(options) };
        skylight::invalidate_primed_key_windows();
        crate::apps::invalidate_frontmost_pid_cache();
        accepted
    }

    /// Poll one window without looking its element up each time.
    fn docked(&mut self, window: u64) -> &mut DockWindow {
        if self.docked.as_ref().is_none_or(|(held, _)| *held != window) {
            self.docked = None;
        }
        let pid = self.pid;
        let (_, docked) = self
            .docked
            .get_or_insert_with(|| (window, DockWindow::new(pid, window as u32)));
        docked
    }
}

impl AppFront for App {
    fn observe(&mut self, window: u64) -> FrontView {
        observe_window(self.pid, window as u32)
    }
    fn frontmost(&mut self) -> bool {
        crate::apps::frontmost_pid_fresh() == Some(self.pid)
    }
    fn hidden(&mut self) -> bool {
        unsafe { self.native.isHidden() }
    }
    fn unhide(&mut self) {
        unsafe { self.native.unhide() };
    }
    fn minimized(&mut self, window: u64) -> Option<bool> {
        self.docked(window).minimized()
    }
    fn unminimize(&mut self, window: u64) {
        self.docked(window).unminimize();
    }
    fn make_key(&mut self, window: u64) -> bool {
        // AX focus can hold while the NSWindow is not key, which leaves the
        // native menu commands disabled.
        let key = skylight::make_exact_window_key(self.pid, window as u32);
        self.activate(NSApplicationActivationOptions::empty()) || key
    }
    fn request_window(&mut self, window: u64) -> Requested {
        // The first activates the process without ordering all its windows,
        // the second makes only this one key.
        Requested {
            process: skylight::set_front_process_persistently(self.pid, window as u32),
            key: skylight::make_exact_window_key(self.pid, window as u32),
            cocoa: self.request_app(),
        }
    }
    fn request_app(&mut self) -> bool {
        self.activate(NSApplicationActivationOptions::NSApplicationActivateAllWindows)
    }
    fn raise(&mut self, window: u64) -> bool {
        raise_exact_window_of_pid(self.pid, window as u32)
    }
    fn visible(&mut self) -> usize {
        observe_visible_windows(self.pid)
    }
    fn off_screen(&mut self) -> Vec<OffScreenWindow> {
        observe_off_screen_windows(self.pid)
    }
    fn scan_dock(&mut self) -> DockScan {
        scan_dock_windows(self.pid)
    }
}

/// The running application for `pid`.
///
/// `runningApplicationWithProcessIdentifier` answers from AppKit's cache of
/// running applications, which can briefly miss a live app (seen right after
/// another app took activation). A nil there is not proof the process exited,
/// so ask the kernel, and wait for AppKit only while the process is alive.
fn running_application(pid: i32) -> Result<Retained<NSRunningApplication>, ActivateFault> {
    await_application(
        || unsafe { NSRunningApplication::runningApplicationWithProcessIdentifier(pid) },
        || process_exists(pid),
        APP_LOOKUP_GRACE,
        APP_LOOKUP_POLL,
    )
}

fn await_application<T>(
    mut lookup: impl FnMut() -> Option<T>,
    mut alive: impl FnMut() -> bool,
    grace: Duration,
    poll: Duration,
) -> Result<T, ActivateFault> {
    desktop()
        .poll(Instant::now() + grace, poll, || match lookup() {
            Some(app) => Some(Ok(app)),
            None => (!alive()).then_some(Err(ActivateFault::ProcessNotFound)),
        })
        .unwrap_or(Err(ActivateFault::NotAnApplication))
}

/// Whether a user could see this window of `pid` once it is on screen.
fn is_ordinary_window(window: &WindowDescription, pid: i32) -> bool {
    window.pid == pid
        && window.layer == 0
        && window.alpha > 0.0
        && window.bounds.width > 1.0
        && window.bounds.height > 1.0
        && !is_description_indicator_shaped(window)
}

/// The ordinary windows `pid` has on screen that a user can see.
fn visible_window_count(windows: &[WindowDescription], pid: i32) -> usize {
    windows
        .iter()
        .filter(|window| window.is_on_screen && is_ordinary_window(window, pid))
        .count()
}

fn observe_visible_windows(pid: i32) -> usize {
    let mut windows = crate::windows::on_screen_descriptions();
    windows.retain(|window| !crate::cursor::overlay::is_overlay_window(window.window_id));
    visible_window_count(&windows, pid)
}

fn observe_off_screen_windows(pid: i32) -> Vec<OffScreenWindow> {
    let seen = crate::windows::pid_layer0_windows_with_space_snapshot(pid);
    off_screen_windows(
        seen.all_descriptions.as_deref().unwrap_or_default(),
        &seen.windows,
        pid,
    )
}

fn off_screen_windows(
    described: &[WindowDescription],
    spaces: &[WindowInfo],
    pid: i32,
) -> Vec<OffScreenWindow> {
    described
        .iter()
        .filter(|window| !window.is_on_screen && is_ordinary_window(window, pid))
        .map(|window| OffScreenWindow {
            window: window.window_id.into(),
            on_other_space: spaces.iter().any(|info| {
                info.window_id == window.window_id
                    && info.on_current_space == Some(false)
                    // A closed window belongs to no Space at all.
                    && info.space_ids.as_ref().is_some_and(|ids| !ids.is_empty())
            }),
        })
        .collect()
}

fn active_display_bounds() -> Vec<WindowBounds> {
    let Ok(displays) = CGDisplay::active_displays() else {
        return Vec::new();
    };
    displays
        .into_iter()
        .map(|display| {
            let bounds = CGDisplay::new(display).bounds();
            WindowBounds {
                x: bounds.origin.x,
                y: bounds.origin.y,
                width: bounds.size.width,
                height: bounds.size.height,
            }
        })
        .collect()
}

fn display_holding(bounds: &WindowBounds, displays: &[WindowBounds]) -> Option<usize> {
    displays
        .iter()
        .enumerate()
        .map(|(index, display)| (index, overlap_area(bounds, display)))
        .filter(|(_, area)| *area > 0.0)
        .max_by(|(_, left), (_, right)| left.total_cmp(right))
        .map(|(index, _)| index)
}

/// `windows` is in WindowServer front-to-back order.
fn front_window_of_process_on_target_display(
    windows: &[WindowDescription],
    displays: &[WindowBounds],
    pid: i32,
    window_id: u32,
) -> Option<u32> {
    let target = windows.iter().find(|w| w.window_id == window_id)?;
    let target_display = display_holding(&target.bounds, displays);
    windows
        .iter()
        .find(|window| {
            window.pid == pid && display_holding(&window.bounds, displays) == target_display
        })
        .map(|window| window.window_id)
}

/// The frontmost layer-0 window above `window_id` that overlaps it, from a
/// front-to-back on-screen layer-0 window list. Bounds alone cannot tell
/// whether it takes pointer events, so it is reported as a possible
/// obstruction.
fn occluding_window(windows: &[WindowDescription], window_id: u32) -> Option<WindowTarget> {
    let target_index = windows.iter().position(|w| w.window_id == window_id)?;
    let target = &windows[target_index];
    windows[..target_index]
        .iter()
        .find(|w| overlap_area(&w.bounds, &target.bounds) > 0.0)
        .map(|w| WindowTarget::new(w.pid as u32, w.window_id.into()))
}

fn exclude_sharing_indicators(
    windows: &mut Vec<WindowDescription>,
    pid: i32,
    window_id: u32,
    identify: impl FnOnce() -> std::collections::HashSet<u32>,
) {
    if windows.iter().any(|window| {
        window.pid == pid
            && window.window_id != window_id
            && is_description_indicator_shaped(window)
    }) {
        let indicators = identify();
        windows.retain(|window| window.pid != pid || !indicators.contains(&window.window_id));
    }
}

fn observe_window(pid: i32, window_id: u32) -> FrontView {
    let mut windows = crate::windows::on_screen_descriptions();
    windows.retain(|window| {
        window.layer == 0 && !crate::cursor::overlay::is_overlay_window(window.window_id)
    });
    let occluder = occluding_window(&windows, window_id);
    exclude_sharing_indicators(
        &mut windows,
        pid,
        window_id,
        crate::windows::window_sharing_indicator_ids,
    );
    let displays = if windows.iter().filter(|w| w.pid == pid).nth(1).is_some() {
        active_display_bounds()
    } else {
        Vec::new()
    };
    FrontView {
        workspace_pid: crate::apps::frontmost_pid_fresh().map(|pid| pid as u32),
        owner_in_front: skylight::front_process_matches(pid, window_id),
        focused: crate::ax::bindings::focused_window_id_of_pid(pid).map(|window| window.own.into()),
        frontmost: windows.first().map(|window| window.window_id.into()),
        first_of_process: front_window_of_process_on_target_display(
            &windows, &displays, pid, window_id,
        )
        .map(u64::from),
        visible: windows
            .iter()
            .any(|window| window.pid == pid && window.window_id == window_id),
        occluder,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cua_driver_core::{os_backend::WindowId, tool::Tool};
    use serde_json::json;

    const NO_WAIT: Duration = Duration::ZERO;
    /// How long core waits for an app to become frontmost.
    const FRONT_WAIT: Duration = Duration::from_millis(900);
    const OWN_PROCESS_CHILD: &str = "CUA_TEST_BRING_TO_FRONT_OWN_PROCESS_CHILD";

    fn side_by_side_displays() -> Vec<WindowBounds> {
        vec![
            WindowBounds {
                x: 0.0,
                y: 0.0,
                width: 1920.0,
                height: 1080.0,
            },
            WindowBounds {
                x: 1920.0,
                y: 0.0,
                width: 1920.0,
                height: 1080.0,
            },
        ]
    }

    fn window(window_id: u32, pid: i32, x: f64) -> WindowDescription {
        window_sized(window_id, pid, 0, x, 800.0, 600.0)
    }

    fn window_sized(
        window_id: u32,
        pid: i32,
        layer: i32,
        x: f64,
        width: f64,
        height: f64,
    ) -> WindowDescription {
        WindowDescription {
            window_id,
            pid,
            app_name: "Target".into(),
            title: format!("window {window_id}"),
            bounds: WindowBounds {
                x,
                y: 100.0,
                width,
                height,
            },
            layer,
            is_on_screen: true,
            alpha: 1.0,
        }
    }

    #[test]
    fn a_live_app_that_appkit_reports_late_is_found() {
        let mut lookups = 0;
        let found = await_application(
            || {
                lookups += 1;
                (lookups == 3).then_some("app")
            },
            || true,
            Duration::from_secs(5),
            NO_WAIT,
        );
        assert_eq!(found, Ok("app"));
        assert_eq!(lookups, 3);
    }

    #[test]
    fn an_exited_process_fails_without_waiting() {
        let started = Instant::now();
        let found = await_application(
            || None::<()>,
            || false,
            Duration::from_secs(5),
            Duration::from_secs(1),
        );
        assert_eq!(found, Err(ActivateFault::ProcessNotFound));
        assert!(started.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn a_live_process_appkit_never_reports_is_not_an_application() {
        let found = await_application(
            || None::<()>,
            || true,
            Duration::from_millis(30),
            Duration::from_millis(5),
        );
        assert_eq!(found, Err(ActivateFault::NotAnApplication));
    }

    #[test]
    fn the_kernel_oracle_tells_a_live_pid_from_a_reaped_one() {
        assert!(process_exists(std::process::id() as i32));
        let mut child = std::process::Command::new("/usr/bin/true").spawn().unwrap();
        let pid = child.id() as i32;
        child.wait().unwrap();
        assert!(!process_exists(pid));
        assert!(!process_exists(0));
        assert!(!process_exists(-1));
    }

    /// Runs in a child process: registering this process with AppKit would
    /// send every other test's input-source call to a main queue the test
    /// harness never drains.
    #[test]
    fn own_process_activation_does_not_block_the_async_worker() {
        if !crate::session::has_graphic_access() {
            eprintln!("skipped: no window server session");
            return;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "os::front::tests::own_process_activation_child",
                "--ignored",
                "--nocapture",
            ])
            .env(OWN_PROCESS_CHILD, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "child failed\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
    }

    #[test]
    #[ignore = "child of own_process_activation_does_not_block_the_async_worker"]
    fn own_process_activation_child() {
        use objc2::{class, msg_send, runtime::AnyObject};
        use std::sync::atomic::{AtomicU32, Ordering};
        use std::sync::Arc;

        assert!(
            std::env::var_os(OWN_PROCESS_CHILD).is_some(),
            "run through own_process_activation_does_not_block_the_async_worker"
        );
        // A Prohibited app never activates, so the process check polls for
        // the whole FRONT_WAIT.
        unsafe {
            let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
            let _: bool = msg_send![app, setActivationPolicy: 2i64];
        }
        let pid = std::process::id() as i32;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let ticks = Arc::new(AtomicU32::new(0));
        let (result, elapsed, ticks_during) = runtime.block_on(async {
            let counter = Arc::clone(&ticks);
            let ticker = tokio::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    counter.fetch_add(1, Ordering::Relaxed);
                }
            });
            let started = Instant::now();
            let result = std::sync::Arc::new(crate::tools::ToolState::new(false, false, None))
                .tool(cua_driver_core::os_backend::Operation::Activate)
                .invoke(json!({ "pid": pid }))
                .await;
            let elapsed = started.elapsed();
            let ticks_during = ticks.load(Ordering::Relaxed);
            ticker.abort();
            (result, elapsed, ticks_during)
        });
        let structured = result.structured_content.expect("structured result");
        assert_eq!(structured["code"], "bring_to_front_process_unverified");
        assert!(elapsed >= FRONT_WAIT, "poll ended early: {elapsed:?}");
        // One worker thread: a blocked invoke lets the ticker run zero times.
        assert!(
            ticks_during >= 20,
            "async worker stalled: {ticks_during} ticks in {elapsed:?}"
        );
        // A call cancelled mid-activation keeps the desktop lane until its
        // worker stops.
        let lane_wait = runtime.block_on(async {
            let call = cua_driver_core::tool::DesktopCall::acquire().await.unwrap();
            let activate = std::sync::Arc::new(crate::tools::ToolState::new(false, false, None))
                .tool(cua_driver_core::os_backend::Operation::Activate);
            let invoke = call.scope(activate.invoke(json!({ "pid": pid })));
            assert!(tokio::time::timeout(Duration::from_millis(100), invoke)
                .await
                .is_err());
            drop(call);
            let started = Instant::now();
            let next = cua_driver_core::tool::DesktopCall::acquire().await;
            assert!(next.is_ok(), "the lane refused instead of waiting");
            started.elapsed()
        });
        assert!(
            lane_wait >= FRONT_WAIT / 2,
            "lane handed on while the worker still ran: {lane_wait:?}"
        );
    }

    #[test]
    fn only_an_overlapping_window_above_the_target_occludes_it() {
        let target = window(7, 42, 100.0);
        let covering = window(400, 200, 300.0);
        assert_eq!(
            occluding_window(&[covering.clone(), target.clone()], 7),
            Some(WindowTarget::new(200, 400))
        );
        // Below the target.
        assert_eq!(
            occluding_window(&[target.clone(), covering.clone()], 7),
            None
        );
        // Front, but on the other display.
        assert_eq!(
            occluding_window(&[window(400, 200, 2000.0), target.clone()], 7),
            None
        );
        // The frontmost of several wins (slice is front to back).
        assert_eq!(
            occluding_window(&[window(500, 300, 500.0), covering.clone(), target], 7),
            Some(WindowTarget::new(300, 500))
        );
        // A target that is not on screen has no occluder to report.
        assert_eq!(occluding_window(&[covering], 7), None);
    }

    #[test]
    fn an_appkit_sharing_indicator_is_not_a_sibling_but_can_still_obscure_the_target() {
        // Front to back: indicator 8 (66x20) in front of target 7, foreign indicator 9 behind.
        let mut windows = vec![
            window_sized(8, 42, 0, 100.0, 66.0, 20.0),
            window(7, 42, 100.0),
            window_sized(9, 99, 0, 200.0, 66.0, 20.0),
        ];
        assert_eq!(occluding_window(&windows, 7).unwrap().window, WindowId(8));
        let mut calls = 0usize;
        exclude_sharing_indicators(&mut windows, 42, 7, || {
            calls += 1;
            [8, 9].into()
        });
        assert_eq!(calls, 1);
        assert_eq!(
            front_window_of_process_on_target_display(&windows, &[], 42, 7),
            Some(7)
        );
        assert!(windows.iter().any(|window| window.window_id == 9));
        // A full-size sibling in front of the target does not trigger the indicator lookup.
        windows.insert(0, window(10, 42, 100.0));
        exclude_sharing_indicators(&mut windows, 42, 7, || {
            panic!("non-indicator sibling must skip sharing-indicator lookup")
        });
        assert_eq!(
            front_window_of_process_on_target_display(&windows, &[], 42, 7),
            Some(10)
        );
    }

    #[test]
    fn exclude_sharing_indicators_gates_lookup_on_indicator_shaped_siblings() {
        let target = window(7, 42, 100.0);
        let skipped_cases = [
            // No sibling at all, even if the target itself is indicator-sized.
            vec![window_sized(7, 42, 0, 100.0, 66.0, 20.0)],
            // Indicator-sized window owned by another pid.
            vec![window_sized(9, 99, 0, 100.0, 66.0, 20.0), target.clone()],
            // Indicator-sized sibling on a non-zero layer.
            vec![window_sized(8, 42, 3, 100.0, 66.0, 20.0), target.clone()],
            // Just outside the 32..=200 x 12..=40 indicator bounds.
            vec![window_sized(8, 42, 0, 100.0, 31.0, 12.0), target.clone()],
            vec![window_sized(8, 42, 0, 100.0, 201.0, 40.0), target.clone()],
            vec![window_sized(8, 42, 0, 100.0, 32.0, 11.0), target.clone()],
            vec![window_sized(8, 42, 0, 100.0, 200.0, 41.0), target.clone()],
        ];
        for mut windows in skipped_cases {
            let before = windows.clone();
            exclude_sharing_indicators(&mut windows, 42, 7, || {
                panic!("lookup must not run without an indicator-shaped sibling of pid 42")
            });
            assert_eq!(windows, before);
        }

        for (width, height) in [(32.0, 12.0), (66.0, 20.0), (200.0, 40.0)] {
            let mut windows = vec![window_sized(8, 42, 0, 100.0, width, height), target.clone()];
            let mut called = false;
            exclude_sharing_indicators(&mut windows, 42, 7, || {
                called = true;
                [8].into()
            });
            assert!(called, "expected lookup for {width}x{height} sibling");
            assert_eq!(windows, vec![target.clone()]);
        }
    }

    #[test]
    fn a_sibling_in_front_on_another_display_leaves_the_target_front_where_it_sits() {
        let windows = vec![window(8, 42, 2000.0), window(7, 42, 100.0)];
        let displays = side_by_side_displays();
        assert_eq!(
            front_window_of_process_on_target_display(&windows, &displays, 42, 7),
            Some(7)
        );
        assert_eq!(
            front_window_of_process_on_target_display(&windows, &displays, 42, 8),
            Some(8)
        );
    }

    #[test]
    fn a_sibling_in_front_on_the_same_display_takes_the_front_position() {
        let windows = vec![
            window(9, 99, 200.0),
            window(8, 42, 500.0),
            window(7, 42, 100.0),
        ];
        assert_eq!(
            front_window_of_process_on_target_display(&windows, &side_by_side_displays(), 42, 7),
            Some(8)
        );
    }

    #[test]
    fn without_display_bounds_every_window_of_the_process_competes() {
        let windows = vec![window(8, 42, 2000.0), window(7, 42, 100.0)];
        assert_eq!(
            front_window_of_process_on_target_display(&windows, &[], 42, 7),
            Some(8)
        );
    }

    #[test]
    fn only_an_ordinary_window_in_a_space_no_display_shows_is_on_another_space() {
        let off = |window: WindowDescription| WindowDescription {
            is_on_screen: false,
            ..window
        };
        let described = [
            window(1, 42, 0.0),
            off(window(2, 42, 0.0)),
            off(window(3, 42, 0.0)),
            off(window(4, 42, 0.0)),
            off(window(5, 99, 0.0)),
            off(window_sized(6, 42, 3, 0.0, 800.0, 600.0)),
        ];
        let space = |window_id, on_current_space, space_ids| WindowInfo {
            window_id,
            pid: 42,
            app_name: "Target".into(),
            title: String::new(),
            bounds: described[0].bounds.clone(),
            layer: 0,
            z_index: None,
            is_on_screen: false,
            current_space_id: Some(1),
            on_current_space,
            space_ids: Some(space_ids),
            kind: Default::default(),
        };
        let spaces = [
            space(2, Some(false), vec![8]),
            // A closed window its app kept belongs to no Space.
            space(3, Some(false), Vec::new()),
            space(4, Some(true), vec![1]),
        ];
        let off_screen = off_screen_windows(&described, &spaces, 42);
        let expected = [(2, true), (3, false), (4, false)];
        assert_eq!(
            off_screen,
            expected.map(|(window, on_other_space)| OffScreenWindow {
                window,
                on_other_space
            })
        );
    }

    #[test]
    fn visible_windows_are_the_ordinary_ones_a_user_can_see() {
        let transparent = WindowDescription {
            alpha: 0.0,
            ..window(4, 42, 0.0)
        };
        let off_screen = WindowDescription {
            is_on_screen: false,
            ..window(5, 42, 0.0)
        };
        let windows = [
            window(1, 42, 0.0),
            window(2, 99, 0.0),
            window_sized(3, 42, 3, 0.0, 800.0, 600.0),
            transparent,
            off_screen,
            window_sized(6, 42, 0, 0.0, 1.0, 1.0),
            window_sized(7, 42, 0, 0.0, 66.0, 20.0),
        ];
        assert_eq!(visible_window_count(&windows, 42), 1);
        assert_eq!(visible_window_count(&windows, 7), 0);
    }
}
