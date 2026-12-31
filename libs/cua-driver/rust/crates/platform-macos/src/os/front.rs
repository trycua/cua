// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The native steps of an activation, for
//! [`bring_window`](cua_driver_core::os::bring_window) and its kin.

use crate::{
    ax::bindings::{raise_exact_window_of_pid, scan_dock_windows, DockRank, DockScan, DockWindow},
    input::skylight,
    os::window_target::process_exists,
    windows::{
        is_description_indicator_shaped, overlap_area, WindowBounds, WindowDescription, WindowInfo,
    },
};
use core_graphics::display::CGDisplay;
use cua_driver_core::{
    desktop_state::{desktop, spawn_blocking},
    os::{
        await_process, borrow_window, bring_window, ActivateWindow, Activation, AppFront,
        FrontView, Refusal, RefusalCode, Requested, WindowTarget,
    },
};
use objc2::rc::Retained;
use objc2_app_kit::{NSApplicationActivationOptions, NSRunningApplication};
use std::time::{Duration, Instant};

/// How long AppKit may lag the kernel (under 200 ms on the E2E guest) before a live pid counts as
/// not an application.
const APP_LOOKUP_GRACE: Duration = Duration::from_secs(1);
const APP_LOOKUP_POLL: Duration = Duration::from_millis(20);
/// How long a window may take to reach the screen, out of the Dock or with a
/// switch to its Space.
const REVEAL_TIMEOUT: Duration = Duration::from_secs(1);
const REVEAL_POLL: Duration = Duration::from_millis(20);
/// How long a hidden app may take to show a window before its minimized ones
/// are looked at.
const UNHIDE_GRACE: Duration = Duration::from_millis(300);

pub(crate) async fn bring_forward(target: &ActivateWindow) -> Result<Activation, Refusal> {
    let (pid, window) = (target.pid, target.window_id);
    spawn_blocking(move || activate(pid, window))
        .await
        .map_err(Refusal::task)?
        .map_err(|refusal| refusal.target(pid, window))
}

/// Blocking.
fn activate(pid: u32, window: Option<u64>) -> Result<Activation, Refusal> {
    let mut app = App::running(pid as i32)?;
    let Some(window) = window else {
        return Ok(app.bring_forward());
    };
    let id = u32::try_from(window).unwrap_or_default();
    let seen = crate::windows::describe_window(id).ok_or_else(|| crate::windows::gone(id))?;
    if seen.pid as u32 != pid {
        let owner = format!("window {window} belongs to pid {}", seen.pid);
        return Err(Refusal::new(RefusalCode::WindowPidMismatch, owner));
    }
    if seen.layer != 0 {
        let layer = format!(
            "window {window} is a menu, panel or overlay (layer {})",
            seen.layer
        );
        return Err(Refusal::new(RefusalCode::ForegroundUnavailable, layer).reason("not_ordinary"));
    }
    Ok(bring_window(&mut app, WindowTarget::new(pid, window)))
}

/// Take the front for one action, and say whether the window was seen there. AppKit does not count
/// an app as active by a SkyLight front alone. Blocking.
pub(crate) fn borrow(pid: i32, window: u32) -> bool {
    App::running(pid)
        .is_ok_and(|mut app| borrow_window(&mut app, WindowTarget::new(pid as u32, window.into())))
}

/// Ask `pid` to take the activation back after [`borrow`]. Best effort.
pub(crate) fn give_back(pid: i32) {
    if !crate::focus_steal::can_restore(pid, None) {
        return;
    }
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
    fn running(pid: i32) -> Result<Self, Refusal> {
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

    /// Whether a user sees a window of the app within `wait`.
    fn shows_within(&self, wait: Duration) -> bool {
        let deadline = Instant::now() + wait;
        desktop()
            .poll(deadline, REVEAL_POLL, || {
                (observe_visible_windows(self.pid) > 0).then_some(())
            })
            .is_some()
    }

    /// Bring the app to the front and make sure it shows a window, out of the
    /// Dock when it would show none.
    fn bring_forward(&mut self) -> Activation {
        // Which windows activation has to bring is only told apart before it.
        let hidden = self.hidden();
        let off_screen = match observe_visible_windows(self.pid) {
            0 => observe_off_screen_windows(self.pid),
            _ => Vec::new(),
        };
        let all = NSApplicationActivationOptions::NSApplicationActivateAllWindows;
        let mut done = Activation {
            pid: self.pid as u32,
            path: "cocoa",
            accepted: self.activate(all),
            ..Activation::default()
        };
        let grace = if hidden { UNHIDE_GRACE } else { Duration::ZERO };
        // Another app can take the front while a window is waited for.
        let front = await_process(|| self.frontmost())
            && (self.shows_within(grace)
                || !self.reveal(&off_screen, &mut done)
                || await_process(|| self.frontmost()));
        if !front {
            done.unmet = vec!["process_activated"];
        }
        done.landed = done.unmet.is_empty();
        done
    }

    /// Restore the primary minimized window of an app that shows none, unless another is on its way
    /// to the screen. Returns whether that took time.
    fn reveal(&mut self, off_screen: &[OffScreenWindow], done: &mut Activation) -> bool {
        let found = self.scan_dock(off_screen);
        let open = |window: &OffScreenWindow| found.open.contains(&window.window);
        let awaited = off_screen.iter().any(open);
        let docked = primary_minimized(&found).filter(|_| !awaited);
        if let Some(window) = docked {
            self.unminimize(window);
            let deadline = Instant::now() + REVEAL_TIMEOUT;
            let restored = desktop().poll(deadline, REVEAL_POLL, || {
                (self.minimized(window) == Some(false)).then_some(())
            });
            if restored.is_some() {
                self.raise(window);
                done.restored = true;
                done.now = Some(window);
            }
        }
        let waits = awaited || done.restored;
        // One can have opened, or answered late.
        if self.shows_within(if waits {
            REVEAL_TIMEOUT
        } else {
            Duration::ZERO
        }) {
            return waits || docked.is_some();
        }
        if docked.is_some() || !found.minimized.is_empty() {
            done.unmet.push("window_visible");
            if !done.restored {
                done.unmet.push("not_minimized");
            }
        } else {
            done.note = Some(if awaited {
                "Its open window is not on screen and may be on another Space.".into()
            } else if found.complete {
                "It has no visible or minimized window.".into()
            } else {
                "It shows no window, and does not say whether it has minimized ones.".into()
            });
        }
        awaited || docked.is_some()
    }

    /// Look into the Dock. The app can leave windows on other Spaces out of its list, so those are
    /// asked for their own state; one that does not read minimized counts as open.
    fn scan_dock(&mut self, off_screen: &[OffScreenWindow]) -> DockScan {
        let mut scan = scan_dock_windows(self.pid);
        let started = Instant::now();
        for &OffScreenWindow { window, .. } in off_screen.iter().filter(|w| w.on_other_space) {
            let listed = scan
                .minimized
                .iter()
                .any(|(docked, _)| *docked == Some(window));
            if listed || scan.open.contains(&window) {
                continue;
            }
            // An app that did not answer the scan does not answer this either.
            scan.complete &= started.elapsed() < REVEAL_TIMEOUT;
            if scan.complete && self.minimized(window) == Some(true) {
                scan.minimized.push((Some(window), DockRank::Standard));
            } else {
                scan.open.push(window);
            }
        }
        scan
    }
}

/// The window to restore for an app that shows none: its main window, else the
/// first standard window, else the first one listed.
fn primary_minimized(found: &DockScan) -> Option<u64> {
    let named = |(window, rank): &(Option<u64>, DockRank)| Some(((*window)?, *rank));
    let windows = found.minimized.iter().filter_map(named);
    windows
        .min_by_key(|(_, rank)| *rank)
        .map(|(window, _)| window)
}

/// A window that was not on screen before its app was activated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct OffScreenWindow {
    window: u64,
    /// It sits on a Space that no display shows.
    on_other_space: bool,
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
            app: self.activate(NSApplicationActivationOptions::NSApplicationActivateAllWindows),
        }
    }
    fn path(requested: Requested, raised: bool) -> &'static str {
        match (requested.process, requested.key, requested.app, raised) {
            (true, true, true, true) => "skylight_process_exact_cocoa_ax",
            (true, true, _, _) => "skylight_process_exact",
            (true, false, _, true) => "skylight_process_ax",
            (true, false, _, false) => "skylight_process",
            (false, true, true, true) => "skylight_exact_cocoa_ax",
            (false, true, _, _) => "skylight_exact",
            (false, false, true, true) => "cocoa_ax",
            (false, false, true, false) => "cocoa",
            (false, false, false, true) => "ax",
            (false, false, false, false) => "none",
        }
    }
    fn raise(&mut self, window: u64) -> bool {
        raise_exact_window_of_pid(self.pid, window as u32)
    }
}

/// The running application for `pid`. AppKit's cache can briefly miss a live app, so ask the
/// kernel, and wait only while the process is alive.
fn running_application(pid: i32) -> Result<Retained<NSRunningApplication>, Refusal> {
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
) -> Result<T, Refusal> {
    let missing = |reason, detail| Refusal::failed(detail).reason(reason);
    desktop()
        .poll(Instant::now() + grace, poll, || match lookup() {
            Some(app) => Some(Ok(app)),
            None => {
                (!alive()).then(|| Err(missing("process_not_found", "the process is not running")))
            }
        })
        .unwrap_or_else(|| {
            Err(missing(
                "not_an_application",
                "the process is not an application",
            ))
        })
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
    let seen = crate::windows::pid_layer0_windows(pid);
    off_screen_windows(&seen.described, &seen.windows, pid)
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

/// The frontmost window above `window_id` that overlaps it. It may still let the pointer through.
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
    use crate::windows::{fixture, listed};
    use cua_driver_core::os::WindowId;

    fn window(window_id: u32, pid: i32, x: f64) -> WindowDescription {
        fixture(window_id, pid, 0, [x, 100.0, 800.0, 600.0])
    }

    fn small(window_id: u32, pid: i32, width: f64, height: f64) -> WindowDescription {
        fixture(window_id, pid, 0, [100.0, 100.0, width, height])
    }

    #[test]
    fn an_app_is_awaited_only_while_its_process_lives() {
        let ms = Duration::from_millis;
        let mut lookups = 0;
        let late = || {
            lookups += 1;
            (lookups == 3).then_some("app")
        };
        let found = await_application(late, || true, ms(5000), Duration::ZERO);
        assert_eq!((found.unwrap(), lookups), ("app", 3));
        let started = Instant::now();
        for (alive, grace, reason) in [
            (false, ms(5000), "process_not_found"),
            (true, ms(30), "not_an_application"),
        ] {
            let missing = await_application(|| None::<()>, || alive, grace, ms(5));
            let refusal = missing.unwrap_err();
            assert_eq!(refusal.fault().unwrap().reason, Some(reason));
        }
        assert!(started.elapsed() < ms(1000));
    }

    #[test]
    fn the_kernel_oracle_tells_a_live_pid_from_a_reaped_one() {
        assert!(process_exists(std::process::id() as i32));
        let mut child = std::process::Command::new("/usr/bin/true").spawn().unwrap();
        let pid = child.id() as i32;
        child.wait().unwrap();
        assert!([pid, 0, -1].into_iter().all(|pid| !process_exists(pid)));
    }

    #[test]
    fn only_an_overlapping_window_above_the_target_occludes_it() {
        let target = || window(7, 42, 100.0);
        let cover = || window(400, 200, 300.0);
        let found = Some(WindowTarget::new(200, 400));
        for (front_to_back, occluder) in [
            (vec![cover(), target()], found),
            (vec![target(), cover()], None),
            // On the other display.
            (vec![window(400, 200, 2000.0), target()], None),
            (vec![cover(), window(500, 300, 500.0), target()], found),
            // A target that is not on screen.
            (vec![cover()], None),
        ] {
            assert_eq!(occluding_window(&front_to_back, 7), occluder);
        }
    }

    #[test]
    fn a_sharing_indicator_is_no_sibling_but_can_obscure_the_target() {
        let mut windows = vec![
            small(8, 42, 66.0, 20.0),
            window(7, 42, 100.0),
            small(9, 99, 66.0, 20.0),
        ];
        assert_eq!(occluding_window(&windows, 7).unwrap().window, WindowId(8));
        exclude_sharing_indicators(&mut windows, 42, 7, || [8, 9].into());
        let left: Vec<_> = windows.iter().map(|window| window.window_id).collect();
        assert_eq!(left, [7, 9]);
    }

    #[test]
    fn indicators_are_asked_for_only_when_a_sibling_has_their_shape() {
        let target = || window(7, 42, 100.0);
        let asked = |mut windows: Vec<WindowDescription>| {
            let mut asked = false;
            exclude_sharing_indicators(&mut windows, 42, 7, || {
                asked = true;
                [8].into()
            });
            asked
        };
        for (width, height, shaped) in [
            (32.0, 12.0, true),
            (66.0, 20.0, true),
            (200.0, 40.0, true),
            (31.0, 12.0, false),
            (201.0, 40.0, false),
            (32.0, 11.0, false),
            (200.0, 41.0, false),
        ] {
            assert_eq!(asked(vec![small(8, 42, width, height), target()]), shaped);
        }
        assert!(!asked(vec![small(7, 42, 66.0, 20.0)]));
        assert!(!asked(vec![small(9, 99, 66.0, 20.0), target()]));
    }

    #[test]
    fn siblings_compete_for_the_front_of_one_display() {
        let display = |x| fixture(0, 0, 0, [x, 0.0, 1920.0, 1080.0]).bounds;
        let displays = [display(0.0), display(1920.0)];
        let first = |windows: &[WindowDescription], displays: &[WindowBounds], id| {
            front_window_of_process_on_target_display(windows, displays, 42, id)
        };
        let apart = [window(8, 42, 2000.0), window(7, 42, 100.0)];
        assert_eq!(first(&apart, &displays, 7), Some(7));
        assert_eq!(first(&apart, &displays, 8), Some(8));
        // Without display bounds every window of the process competes.
        assert_eq!(first(&apart, &[], 7), Some(8));
        let together = [
            window(9, 99, 200.0),
            window(8, 42, 500.0),
            window(7, 42, 100.0),
        ];
        assert_eq!(first(&together, &displays, 7), Some(8));
    }

    #[test]
    fn only_an_ordinary_window_in_a_space_no_display_shows_is_on_another_space() {
        let off = |mut window: WindowDescription| {
            window.is_on_screen = false;
            window
        };
        let described = [
            window(1, 42, 0.0),
            off(window(2, 42, 0.0)),
            off(window(3, 42, 0.0)),
            off(window(4, 42, 0.0)),
            off(window(5, 99, 0.0)),
            off(fixture(6, 42, 3, [0.0, 0.0, 800.0, 600.0])),
        ];
        let space = |id, on_current_space, space_ids| WindowInfo {
            on_current_space: Some(on_current_space),
            space_ids: Some(space_ids),
            ..listed(window(id, 42, 0.0))
        };
        let spaces = [
            space(2, false, vec![8]),
            // A closed window its app kept belongs to no Space.
            space(3, false, Vec::new()),
            space(4, true, vec![1]),
        ];
        let found = off_screen_windows(&described, &spaces, 42);
        let found: Vec<_> = found.iter().map(|w| (w.window, w.on_other_space)).collect();
        assert_eq!(found, [(2, true), (3, false), (4, false)]);
    }

    #[test]
    fn the_main_window_leaves_the_dock_first_and_one_without_an_id_never() {
        use DockRank::{Main, Other, Standard};
        for (minimized, first) in [
            (
                vec![
                    (Some(1), Other),
                    (Some(2), Standard),
                    (Some(3), Main),
                    (None, Main),
                ],
                Some(3),
            ),
            (vec![(Some(1), Other), (Some(4), Other)], Some(1)),
            (vec![(None, Main)], None),
        ] {
            let scan = DockScan {
                minimized,
                ..DockScan::default()
            };
            assert_eq!(primary_minimized(&scan), first);
        }
    }

    #[test]
    fn visible_windows_are_the_ordinary_ones_a_user_can_see() {
        let mut windows = [
            window(1, 42, 0.0),
            window(2, 99, 0.0),
            fixture(3, 42, 3, [0.0, 0.0, 800.0, 600.0]),
            window(4, 42, 0.0),
            window(5, 42, 0.0),
            small(6, 42, 1.0, 1.0),
            small(7, 42, 66.0, 20.0),
        ];
        windows[3].alpha = 0.0;
        windows[4].is_on_screen = false;
        assert_eq!(visible_window_count(&windows, 42), 1);
        assert_eq!(visible_window_count(&windows, 7), 0);
    }
}
