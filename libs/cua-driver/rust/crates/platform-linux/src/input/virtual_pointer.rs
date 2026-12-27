// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Background pointer input as real events from the session's own master
//! pointer, so the user's pointer and focus stay put.

use super::*;

#[derive(Clone, Debug)]
pub(crate) struct VirtualPointerDrag {
    pub target_window: u64,
    pub button: u8,
    /// Screen-coordinate waypoints. The pointer presses once at `path[0]`,
    /// glides through every waypoint (arc-length interpolated), and releases
    /// once at the last point — a single continuous held drag, so a curved
    /// path (e.g. a sampled y = f(x)) draws as one smooth stroke rather than
    /// a chain of press/release dabs. Must contain >= 2 points.
    pub path: Vec<(i32, i32)>,
    pub duration_ms: u64,
    pub steps: usize,
}

/// The point `fraction` (0 to 1) of the way along `points`, by arc length.
/// X11 rounds it to pixels; the nested compositor takes fractional,
/// window-local coordinates. Refuses an empty or non-finite path.
pub(crate) fn along_path<T: Copy + Into<f64>>(
    points: &[(T, T)],
    fraction: f64,
) -> Result<(f64, f64)> {
    let points = || points.iter().map(|&(x, y)| (x.into(), y.into()));
    let segments = || points().zip(points().skip(1));
    let length = |((x0, y0), (x1, y1)): ((f64, f64), (f64, f64))| (x1 - x0).hypot(y1 - y0);
    let end = points().last().context("drag path is empty")?;
    let total: f64 = segments().map(length).sum();
    anyhow::ensure!(
        total.is_finite() && end.0.is_finite() && end.1.is_finite(),
        "drag coordinates and distances must be finite"
    );
    let mut left = total * fraction.clamp(0.0, 1.0);
    for segment @ ((x0, y0), (x1, y1)) in segments() {
        let length = length(segment);
        if length > 0.0 && left <= length {
            let part = left / length;
            return Ok((x0 + (x1 - x0) * part, y0 + (y1 - y0) * part));
        }
        left -= length;
    }
    Ok(end)
}

/// [`along_path`] on the X11 pixel grid, for step `step` of `steps`.
pub(super) fn path_pixel(points: &[(i32, i32)], step: usize, steps: usize) -> Result<(i32, i32)> {
    let (x, y) = along_path(points, step as f64 / steps as f64)?;
    Ok((x.round() as i32, y.round() as i32))
}

/// Sample `y = f(x)` over `[x_from, x_to]` into `samples` window-local
/// waypoints. Evaluated with meval (sin/cos/^/etc.); non-finite outputs
/// (ln of a negative, 1/0, …) are dropped. Errors on a bad expression or
/// fewer than 2 finite points.
pub(crate) fn sample_function(
    expr: &str,
    x_from: f64,
    x_to: f64,
    samples: u64,
) -> Result<Vec<(f64, f64)>> {
    let parsed: meval::Expr = expr
        .parse()
        .map_err(|e| anyhow!("invalid fn '{expr}': {e}"))?;
    let f = parsed
        .bind("x")
        .map_err(|e| anyhow!("fn must be in terms of x: {e}"))?;
    let n = samples.max(2);
    let mut pts = Vec::with_capacity(n as usize);
    for i in 0..n {
        let x = x_from + (x_to - x_from) * (i as f64) / ((n - 1) as f64);
        let y = f(x);
        if x.is_finite() && y.is_finite() {
            pts.push((x, y));
        }
    }
    if pts.len() < 2 {
        bail!("fn produced fewer than 2 finite points over the domain");
    }
    Ok(pts)
}

/// Result `path` for pointer actions delivered as real button events from the
/// session's MPX virtual master pointer.
pub(crate) const MPX_POINTER_PATH: &str = "mpx_pointer";

pub(super) fn button_code(button: u8) -> Result<Key> {
    match button {
        1 => Ok(Key::BTN_LEFT),
        2 => Ok(Key::BTN_MIDDLE),
        3 => Ok(Key::BTN_RIGHT),
        _ => bail!("unsupported button {button} for uinput pointer"),
    }
}

pub(super) fn emit_button(
    req: Request<'_>,
    device: &mut VirtualDevice,
    button: u8,
    press: bool,
) -> Result<()> {
    let code = button_code(button)?;
    let event = [InputEvent::new(EventType::KEY, code.0, i32::from(press))];
    if press {
        req.send(|| device.emit(&event))?;
    } else {
        device.emit(&event)?;
    }
    Ok(())
}

/// Emit a release for `button` regardless of state; the kernel drops a
/// release for a button that is not held, so this is safe to call on every
/// exit path of a press train or gesture.
pub(super) fn release_button_best_effort(device: &mut VirtualDevice, button: u8) {
    if let Err(error) = emit_button(Request::default(), device, button, false) {
        tracing::warn!("virtual pointer button {button} release failed: {error:#}");
    }
}

pub(super) fn emit_relative_motion(
    req: Request<'_>,
    device: &mut VirtualDevice,
    dx: i32,
    dy: i32,
) -> Result<()> {
    let mut events = Vec::with_capacity(2);
    if dx != 0 {
        events.push(InputEvent::new(
            EventType::RELATIVE,
            RelativeAxisType::REL_X.0,
            dx,
        ));
    }
    if dy != 0 {
        events.push(InputEvent::new(
            EventType::RELATIVE,
            RelativeAxisType::REL_Y.0,
            dy,
        ));
    }
    if events.is_empty() {
        return Ok(());
    }
    req.send(|| device.emit(&events))?;
    Ok(())
}

/// Emit one wheel detent on the uinput slave. `horizontal` selects REL_HWHEEL
/// (positive = right) over REL_WHEEL (positive = up); `value` is the signed
/// detent count. libinput translates these into the XI2 scroll events GTK reads.
pub(super) fn emit_scroll(
    req: Request<'_>,
    device: &mut VirtualDevice,
    horizontal: bool,
    value: i32,
) -> Result<()> {
    let axis = if horizontal {
        RelativeAxisType::REL_HWHEEL
    } else {
        RelativeAxisType::REL_WHEEL
    };
    req.send(|| device.emit(&[InputEvent::new(EventType::RELATIVE, axis.0, value)]))?;
    Ok(())
}

pub(crate) fn send_parallel_virtual_pointer_drags(
    req: Request<'_>,
    drags: &[(String, VirtualPointerDrag)],
) -> Result<()> {
    let Some((first, _)) = drags.first() else {
        return Ok(());
    };
    let mut pool = mpx_op_guard(first);
    for (cursor_id, _) in &drags[1..] {
        pool.mark_used(cursor_id);
    }
    struct ActiveDrag<'a> {
        cursor_id: &'a str,
        ids: MasterPointerIds,
        drag: &'a VirtualPointerDrag,
        steps: usize,
        step_delay: Duration,
        current_step: usize,
        next_at: std::time::Instant,
        last_x: i32,
        last_y: i32,
    }

    let start_at = std::time::Instant::now() + Duration::from_millis(120);
    let mut active = Vec::with_capacity(drags.len());

    with_virtual_pointer(|display| {
        let result = (|| -> Result<()> {
            for (cursor_id, drag) in drags {
                let (ids, _) = pool.pointer_for(req, display, cursor_id)?;
                let start = *drag.path.first().unwrap_or(&(0, 0));
                active.push(ActiveDrag {
                    cursor_id,
                    ids,
                    drag,
                    steps: drag.steps.max(1),
                    step_delay: Duration::from_millis(drag.duration_ms / drag.steps.max(1) as u64),
                    current_step: 0,
                    next_at: start_at,
                    last_x: start.0,
                    last_y: start.1,
                });
            }

            let now = std::time::Instant::now();
            if start_at > now {
                req.pause(start_at - now);
            }

            // Press each drag straight from its virtual master (see
            // `send_virtual_pointer_click` for why there is no XI2 shield grab:
            // on this server the grab-and-replay swallowed the press). The press
            // point must not be covered by another toplevel.
            let probe = probe_after_sync(display)?;
            for item in &active {
                let start = *item.drag.path.first().unwrap_or(&(0, 0));
                check_point(&probe, item.drag.target_window, start.0, start.1)?;
                thaw_device(display, item.ids.pointer_id);
                warp_master_pointer(req, display, item.ids, start.0, start.1)?;
                emit_button(req, pool.pointer(item.cursor_id)?, item.drag.button, true)?;
            }
            req.pause(Duration::from_millis(40));

            while active.iter().any(|item| item.current_step < item.steps) {
                let now = std::time::Instant::now();
                let mut advanced = false;
                let mut next_deadline = None;

                for item in &mut active {
                    if item.current_step >= item.steps {
                        continue;
                    }
                    if now >= item.next_at {
                        item.current_step += 1;
                        let (ix, iy) = path_pixel(&item.drag.path, item.current_step, item.steps)?;
                        let dx = ix - item.last_x;
                        let dy = iy - item.last_y;
                        if dx != 0 || dy != 0 {
                            emit_relative_motion(req, pool.pointer(item.cursor_id)?, dx, dy)?;
                            // Keep the agent cursor overlay tracking the drag so
                            // the gesture is visible, not just its endpoints.
                            OVERLAY.send(
                                item.cursor_id,
                                OverlayCommand::SnapTo {
                                    x: ix as f64,
                                    y: iy as f64,
                                },
                            );
                        }
                        item.last_x = ix;
                        item.last_y = iy;
                        item.next_at = now + item.step_delay;
                        advanced = true;
                    }
                    if item.current_step < item.steps {
                        next_deadline = Some(match next_deadline {
                            Some(deadline) => std::cmp::min(deadline, item.next_at),
                            None => item.next_at,
                        });
                    }
                }

                if !advanced {
                    if let Some(deadline) = next_deadline {
                        let now = std::time::Instant::now();
                        if deadline > now {
                            req.pause(deadline - now);
                        }
                    }
                }
            }

            for item in &active {
                emit_button(req, pool.pointer(item.cursor_id)?, item.drag.button, false)?;
            }
            Ok(())
        })();
        // Whatever happened above, no virtual master may keep a button held
        // (a stuck Button1 poisons the core modifier state for later chords).
        for (cursor_id, drag) in drags {
            if let Ok(device) = pool.pointer(cursor_id) {
                release_button_best_effort(device, drag.button);
            }
        }
        result
    })
}

/// A discrete no-focus-steal pointer click driven through the same real-input
/// pipeline as [`send_parallel_virtual_pointer_drags`] — MPX master pointer +
/// uinput slave — reduced to a press/release (or a short press/release train
/// for `count` > 1) at one screen point.
///
/// This is what lands **right / middle / double** clicks (and any left click
/// the AT-SPI path can't actuate) on XInput2 toolkits: GTK3/4, VCL, Qt and
/// Chromium silently drop synthetic `XSendEvent` pointer events, so those
/// clicks are otherwise no-ops. Coordinates are screen-absolute;
/// `target_window` is the X11 toplevel the caller means to hit. The press is
/// delivered straight from the virtual master: no XI2 shield grab. On GNOME
/// (mutter) the click-to-focus passive grab is installed for the Virtual Core
/// Pointer only, so a second master's press never activates the window; the
/// grab-and-replay "shield" that was meant to hide the press from the WM
/// instead swallowed it on this server (the replayed press never reached the
/// application) and left the device frozen. Focus is still saved and restored
/// around the click for WMs that do grab every master device. `button` is an
/// X button number (1=left, 2=middle, 3=right); `count` >= 1 (2 = double-click).
#[derive(Clone, Debug)]
pub(crate) struct VirtualPointerClick {
    pub target_window: u64,
    pub x: i32,
    pub y: i32,
    pub button: u8,
    pub count: usize,
}

/// Land a discrete click via the MPX real-input pipeline (see
/// [`VirtualPointerClick`]). Refuses with [`TargetOccluded`] when another
/// toplevel covers the point. Returns the post-checks the tool reports.
pub(crate) fn send_virtual_pointer_click(
    req: Request<'_>,
    cursor_id: &str,
    click: &VirtualPointerClick,
) -> Result<PointerEffect> {
    let mut pool = mpx_op_guard(cursor_id);
    with_virtual_pointer(|display| {
        let probe = probe_after_sync(display)?;
        let saved = probe.focus_pair();
        let retargeted_to = check_point(&probe, click.target_window, click.x, click.y)?;
        let (ids, device) = pool.pointer_for(req, display, cursor_id)?;
        let count = click.count.max(1);
        // A device left frozen by an earlier synchronous grab (a WM that never
        // replayed) would queue this press forever.
        thaw_device(display, ids.pointer_id);
        warp_master_pointer(req, display, ids, click.x, click.y)?;
        let before = PointerObservation::read(
            display,
            &probe,
            saved,
            Some(click.target_window),
            (click.x, click.y),
        );
        let train = (|| -> Result<_> {
            let mut release = None;
            for i in 0..count {
                emit_button(req, device, click.button, true)?;
                // A real press and release are separate evdev frames; give
                // the toolkit a press it can see before the release lands.
                req.pause(VIRTUAL_PRESS_HOLD);
                release = before_release();
                emit_button(req, device, click.button, false)?;
                // Multi-click cadence: keep press→press well under the toolkit
                // double-click threshold (GTK default 250 ms) so count=2 lands
                // as a real double-click, not two singles.
                if count > 1 && i + 1 < count {
                    req.pause(Duration::from_millis(CLICK_DELAY_MS));
                }
            }
            Ok(release)
        })();
        // Never leave the button held: a stuck Button1 on the virtual master
        // sets bit 8 of the core modifier state (Orca's modifier), so every
        // later virtual-keyboard chord would open Orca's preferences.
        release_button_best_effort(device, click.button);
        wait_for_pointer_effect(req, train?);
        let mut effect = before.finish(display);
        effect.retargeted_to = retargeted_to;
        let target_pid = if effect.popups.is_empty() {
            None
        } else {
            probe.popup_owner(click.target_window as Window)
        };
        pool.track_click_popups(
            cursor_id,
            effect
                .popups
                .iter()
                .filter(|popup| popup.pid.is_some() && popup.pid == target_pid)
                .map(|popup| popup.window),
        );
        Ok(effect)
    })
}

/// One held drag on the session's virtual master pointer: press at
/// `path[0]`, glide through the waypoints, release at the end. Same delivery
/// rules as [`send_virtual_pointer_click`] (no shield grab, occlusion refusal
/// at the press point, focus saved and restored).
pub(crate) fn send_virtual_pointer_drag(
    req: Request<'_>,
    cursor_id: &str,
    drag: &VirtualPointerDrag,
) -> Result<PointerEffect> {
    let mut pool = mpx_op_guard(cursor_id);
    with_virtual_pointer(|display| {
        if drag.path.len() < 2 {
            bail!("drag path needs at least 2 points");
        }
        let start = drag.path[0];
        let end = drag.path[drag.path.len() - 1];
        let probe = probe_after_sync(display)?;
        let saved = probe.focus_pair();
        let retargeted_to = check_point(&probe, drag.target_window, start.0, start.1)?;
        let (ids, device) = pool.pointer_for(req, display, cursor_id)?;
        let steps = drag.steps.max(1);
        let step_delay = Duration::from_millis(drag.duration_ms / steps as u64);
        thaw_device(display, ids.pointer_id);
        warp_master_pointer(req, display, ids, start.0, start.1)?;
        let before =
            PointerObservation::read(display, &probe, saved, Some(drag.target_window), end);
        let gesture = (|| -> Result<_> {
            emit_button(req, device, drag.button, true)?;
            // Let the toolkit register the press (and arm its drag threshold)
            // before the first motion.
            req.pause(Duration::from_millis(40));
            let (mut last_x, mut last_y) = start;
            for step in 1..=steps {
                let (ix, iy) = path_pixel(&drag.path, step, steps)?;
                let (dx, dy) = (ix - last_x, iy - last_y);
                if dx != 0 || dy != 0 {
                    emit_relative_motion(req, device, dx, dy)?;
                    OVERLAY.send(
                        cursor_id,
                        OverlayCommand::SnapTo {
                            x: ix as f64,
                            y: iy as f64,
                        },
                    );
                }
                last_x = ix;
                last_y = iy;
                req.pause(step_delay);
            }
            // Relative motion accumulates libinput rounding; pin the release
            // to the exact end point before letting go.
            warp_master_pointer(req, display, ids, end.0, end.1)?;
            req.pause(Duration::from_millis(20));

            let release = before_release();
            emit_button(req, device, drag.button, false)?;
            Ok(release)
        })();
        // Release on every exit path (see `send_virtual_pointer_click`).
        release_button_best_effort(device, drag.button);
        wait_for_pointer_effect(req, gesture?);
        let mut effect = before.finish(display);
        effect.retargeted_to = retargeted_to;
        Ok(effect)
    })
}

/// A discrete no-focus-steal scroll driven through the MPX master pointer +
/// uinput slave. Unlike a click it needs no shield grab: WMs don't focus on
/// wheel input, and libinput turns the emitted REL_WHEEL/REL_HWHEEL detents into
/// the XI2 smooth-scroll events GTK consumes — where synthetic Button4-7
/// `XSendEvent`s are dropped. `x`,`y` are the screen point to scroll over (the
/// scroll lands on whatever window owns that pixel under our master pointer);
/// `ticks` is a signed detent count (+up / +right per evdev convention).
#[derive(Clone, Debug)]
pub(crate) struct VirtualPointerScroll {
    pub target_window: u64,
    pub x: i32,
    pub y: i32,
    pub horizontal: bool,
    pub ticks: i32,
}

/// Land a discrete scroll via the MPX real-input pipeline (see
/// [`VirtualPointerScroll`]). Warps the dedicated master pointer over the target
/// point, then emits `|ticks|` wheel detents on the uinput slave. Focus is restored on exit.
pub(crate) fn send_virtual_pointer_scroll(
    req: Request<'_>,
    cursor_id: &str,
    scroll: &VirtualPointerScroll,
) -> Result<()> {
    let mut pool = mpx_op_guard(cursor_id);
    with_virtual_pointer(|display| {
        let (ids, device) = pool.pointer_for(req, display, cursor_id)?;

        warp_master_pointer(req, display, ids, scroll.x, scroll.y)?;
        let detents = scroll.ticks.unsigned_abs() as usize;
        if detents == 0 {
            return Ok(());
        }
        prime_scroll_slave(req, display, ids, device, scroll.x, scroll.y);
        settle_pointer_enter(scroll.target_window);
        let unit = if scroll.ticks >= 0 { 1 } else { -1 };
        for _ in 0..detents {
            emit_scroll(req, device, scroll.horizontal, unit)?;
            req.pause(Duration::from_millis(CLICK_DELAY_MS));
        }
        Ok(())
    })
}

/// The motion of one master pointer, reported by the server as it moves it.
/// Empty when the server refuses the selection.
pub(super) struct PointerMotion(pub(super) Option<RustConnection>);

impl PointerMotion {
    /// Pause between two looks at a pointer whose motion cannot be watched.
    pub(super) const UNFED: Duration = Duration::from_millis(2);
    /// Longest trust in the reports of one that is watched.
    pub(super) const MISSED: Duration = Duration::from_millis(50);

    /// Only motion after this call is reported.
    pub(super) fn watch(display: Option<&str>, pointer_id: i32) -> Self {
        use x11rb::protocol::xinput::{ConnectionExt as _, EventMask, XIEventMask};
        let connect = || {
            let (conn, screen) = RustConnection::connect(display).ok()?;
            // Raw events reach a root selection whatever window has the pointer.
            conn.xinput_xi_query_version(2, 2).ok()?.reply().ok()?;
            let motion = EventMask {
                deviceid: u16::try_from(pointer_id).ok()?,
                mask: vec![XIEventMask::RAW_MOTION],
            };
            let root = conn.setup().roots[screen].root;
            let selected = conn.xinput_xi_select_events(root, &[motion]).ok()?;
            selected.check().ok()?;
            Some(conn)
        };
        Self(connect())
    }

    /// Wait for one report not waited for before, for at most `left`.
    pub(super) fn pause(&self, left: Duration) {
        let Some(conn) = &self.0 else {
            return sleep(Self::UNFED.min(left));
        };
        let until = Instant::now() + Self::MISSED.min(left);
        while let Some(event) = event_before(conn, until) {
            if matches!(event, x11rb::protocol::Event::XinputRawMotion(_)) {
                return;
            }
        }
        // A lost connection answers at once.
        sleep(Self::UNFED.min(until.saturating_duration_since(Instant::now())));
    }
}

/// Emit a relative step on the uinput slave and wait until the server has
/// moved the master to `expect`. `motion` watches that master.
pub(super) fn step_and_confirm(
    req: Request<'_>,
    display: *mut x11::xlib::Display,
    ids: MasterPointerIds,
    device: &mut VirtualDevice,
    motion: &PointerMotion,
    dx: i32,
    expect: (i32, i32),
) -> bool {
    if emit_relative_motion(req, device, dx, 0).is_err() {
        return false;
    }
    cua_driver_core::pacing::await_until(
        Duration::from_millis(300),
        |left| motion.pause(left),
        || {
            master_input(display, ids.pointer_id)
                .is_some_and(|state| state.position == expect)
                .then_some(())
        },
    )
    .is_some()
}

/// Make the uinput slave the master's last-used device before the first
/// wheel detent.
///
/// After `XIWarpPointer` the first detent arrives as a slave switch (Qt's
/// input log shows a valuator re-read ahead of every scroll, not only the
/// first): the server sends a `DeviceChanged(SlaveSwitch)` first, and Qt
/// answers it by re-reading the slave's scroll valuators with a synchronous
/// `XIQueryDevice`. When that
/// query runs after the server already applied the next detents, Qt takes the
/// post-scroll value as its baseline and the detents cancel out: 3 down moved
/// a Qt list 0 rows (trycua/cua#7369, Qt 5.15 and 6.4 on Xorg). A one-pixel
/// step and back on the slave makes the switch happen now, with nothing to
/// lose; [`settle_pointer_enter`] then waits until the target has handled it.
pub(super) fn prime_scroll_slave(
    req: Request<'_>,
    display: *mut x11::xlib::Display,
    ids: MasterPointerIds,
    device: &mut VirtualDevice,
    x: i32,
    y: i32,
) {
    let step = if x > 0 { -1 } else { 1 };
    let motion = PointerMotion::watch(None, ids.pointer_id);
    if step_and_confirm(req, display, ids, device, &motion, step, (x + step, y)) {
        step_and_confirm(req, display, ids, device, &motion, -step, (x, y));
    }
}

/// Wait until the target has handled the events the warp and the slave
/// switch just caused.
///
/// Qt re-reads its scroll devices' valuators (a synchronous `XIQueryDevice`)
/// when a pointer enters one of its windows and on a slave switch, because
/// the valuator may have moved elsewhere. A wheel detent the server applied
/// before that re-read is folded into Qt's baseline, so it is lost, and the
/// detents read against the later baseline scroll the wrong way: 3 down moved
/// a Qt list 0 or 2 detents (trycua/cua#7369). A `_NET_WM_PING` sent now sits
/// behind those events in the target's queue, so its answer means the re-read
/// is done and every detent from here on counts.
pub(super) fn settle_pointer_enter(target_window: u64) {
    let Ok((conn, _)) = RustConnection::connect(None) else {
        return;
    };
    let Ok(window) = Window::try_from(target_window) else {
        return;
    };
    if sync_client(&conn, Some(window)) != ClientSync::Confirmed {
        // No ping support or no answer: give the app's event loop a moment.
        sleep(Duration::from_millis(60));
    }
}
