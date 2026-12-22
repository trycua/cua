// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The tool call a blocking input worker serves.
//!
//! A tool call stops waiting for its blocking worker at its deadline, but
//! the worker cannot be cancelled: it keeps running on the blocking pool.
//! Two mechanisms limit what it does afterwards.
//!
//! Send admission: an input route that reads the [`Action`] bound to its
//! thread hands no further event to the compositor once the call is over.
//! Releasing a held button or key is cleanup and still goes out. A route
//! that does not read the action is not stopped: a `wtype` child already
//! running keeps sending until it exits.
//!
//! Successor isolation: the action keeps the call's desktop lease until its
//! last holder drops, so whatever still goes out, cleanup or such a child,
//! ends before the next desktop action starts.

use std::cell::RefCell;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use cua_driver_core::desktop_state::Dispatch;

use super::delivery::{
    hyprland_input_result, isolated_hyprland_refusal, plugin_refusal, BackgroundPointerFailed,
    PointerRoute,
};
use crate::interaction::facts::Toolkit;
use crate::interaction::{recorded, Admitted, WindowInputRoute};
use crate::layout::space::{Aimed, Point, WindowLocal};
use crate::wayland::{self, cua_compositor as inject, hyprland_input as plugin};
use cua_driver_core::action_record::ActualDelivery;
use cua_driver_core::{action_record::ActionTransport, protocol::ToolResult};
use serde_json::Value;

/// Keep the background guard through the complete X11 dispatch.
pub(crate) fn x11_background_click(
    pid: u32,
    body: impl FnOnce() -> anyhow::Result<PointerRoute>,
) -> anyhow::Result<PointerRoute> {
    let (mut route, guard) = crate::input::focus_guard::guarded(Some(pid), body)?;
    if let PointerRoute::Mpx(effect) = &mut route {
        effect.focus_guard = guard;
    }
    Ok(route)
}

/// Select a sender before any input. A failed MPX attempt cannot be
/// replayed as XSendEvent, even on clients that accept synthetic events.
pub(crate) fn x11_pixel_click(
    cursor_id: &str,
    xid: u64,
    local: Point<WindowLocal>,
    button: u8,
    count: usize,
    modifiers: &[String],
) -> Result<PointerRoute> {
    let (lx, ly) = local.xy();
    if modifiers.is_empty() && super::real_pointer_input_available() {
        let (sx, sy) = crate::layout::space::local_to_screen(xid, f64::from(lx), f64::from(ly))?;
        match crate::input::send_virtual_pointer_click(
            cursor_id,
            &crate::input::VirtualPointerClick {
                target_window: xid,
                x: sx.round() as i32,
                y: sy.round() as i32,
                button,
                count,
            },
        ) {
            Ok(mut effect) => {
                effect.window_point = Some((lx, ly));
                return Ok(PointerRoute::Mpx(effect));
            }
            Err(error) if crate::input::is_uinput_unavailable(&error) => return Err(error),
            Err(error)
                if error
                    .downcast_ref::<crate::input::TargetOccluded>()
                    .is_some()
                    || error
                        .downcast_ref::<crate::input::PointOutsideWindow>()
                        .is_some() =>
            {
                return Err(error)
            }
            Err(error)
                if crate::x11::window_pid(xid)
                    .is_some_and(|pid| Toolkit::observe(pid).drops_synthetic_pointer()) =>
            {
                tracing::warn!(
                    "MPX click failed on a toolkit that drops synthetic pointer events: {error:#}"
                );
                return Err(BackgroundPointerFailed {
                    reason: format!("{error:#}"),
                }
                .into());
            }
            Err(error) => return Err(error),
        }
    }
    if crate::x11::window_pid(xid)
        .is_some_and(|pid| Toolkit::observe(pid).drops_synthetic_pointer())
    {
        return Err(BackgroundPointerFailed {
            reason: "the target toolkit discards synthetic pointer events".to_owned(),
        }
        .into());
    }
    let modifiers = modifiers.iter().map(String::as_str).collect::<Vec<_>>();
    super::send_click_with_modifiers(xid, lx, ly, count, button, &modifiers)?;
    Ok(PointerRoute::Synthetic)
}

/// Keep the original window-local subpixel position for exact-target routes.
/// Shared pointer devices use its attested, rounded desktop position.
#[derive(Clone, Copy)]
pub(crate) struct WindowPoint {
    pub(crate) local: Point<WindowLocal, f64>,
    pub(crate) aimed: Aimed,
}

impl WindowPoint {
    pub(crate) fn resolve(pid: u32, id: u64, (x, y): (f64, f64)) -> Result<Self> {
        anyhow::ensure!(
            x.is_finite() && y.is_finite() && x >= 0. && y >= 0.,
            "point_outside_window"
        );
        let aimed = Aimed::for_owner(pid, id, x.round() as i32, y.round() as i32)?;
        Ok(Self {
            local: Point::new(x, y),
            aimed,
        })
    }

    pub(crate) fn element(pid: u32, id: u64, token: &crate::atspi::TokenElement) -> Result<Self> {
        let (record, (x, y)) = token.observed.local_center(pid, Some(id))?;
        let aimed = Aimed::local(
            &crate::layout::LayoutSnapshot::current()?,
            &record,
            Point::new(x.floor() as i32, y.floor() as i32),
        )?;
        Ok(Self {
            local: Point::new(x, y),
            aimed,
        })
    }
    pub(crate) fn xy(self) -> (i32, i32) {
        self.aimed.xy()
    }
}

/// The intent that survives route selection. None of these commands chooses a
/// compositor or carries permission to switch the user's focus.
pub(crate) enum WindowCommand {
    Activate,
    Hover {
        x: f64,
        y: f64,
    },
    Click {
        point: WindowPoint,
        button: u8,
        count: usize,
    },
    Drag {
        from: WindowPoint,
        to: WindowPoint,
        steps: usize,
        button: u8,
        duration_ms: u64,
    },
    Scroll {
        point: Option<WindowPoint>,
        direction: String,
        amount: usize,
        by: cua_driver_contract::ScrollBy,
    },
    Key {
        key: String,
        modifiers: Vec<String>,
    },
    Text {
        text: String,
        pacing: super::TypePacing,
    },
}

impl WindowCommand {
    fn aim(&self) -> Result<Option<Aimed>> {
        Ok(match self {
            Self::Click { point, .. }
            | Self::Scroll {
                point: Some(point), ..
            } => Some(point.aimed),
            Self::Drag { from, to, .. } => {
                anyhow::ensure!(from.aimed.same_target(to.aimed), "geometry_changed");
                Some(from.aimed)
            }
            _ => None,
        })
    }
    fn inject(self, pid: u32, id: u64, plan: Admitted) -> Result<ActionTransport> {
        if let Some(aim) = self.aim()? {
            aim.check_target(pid, id)?;
        }
        match self {
            Self::Key { key, mut modifiers } => {
                if modifiers.is_empty() {
                    inject::press_key(pid, id, &key)?;
                } else {
                    modifiers.push(key);
                    inject::hotkey(pid, id, &modifiers)?;
                }
            }
            Self::Text { text, .. } => inject::type_text(pid, id, &text)?,
            Self::Click {
                point,
                button,
                count,
            } => {
                let (x, y) = point.local.xy();
                inject::click(pid, id, x, y, count.try_into()?, button)?;
            }
            Self::Drag {
                from,
                to,
                steps,
                button,
                ..
            } => {
                inject::drag(
                    pid,
                    id,
                    from.local.xy(),
                    to.local.xy(),
                    steps,
                    button.into(),
                )?;
            }
            Self::Scroll {
                point: Some(point),
                direction,
                amount,
                by,
            } => {
                let (x, y) = point.local.xy();
                inject::scroll(pid, id, x, y, &direction, plan.wheel_ticks(amount, by))?;
            }
            _ => bail!("background_unavailable: no exact-target delivery for this action"),
        }
        Ok(ActionTransport::LinuxCuaCompositorInject)
    }

    fn shared(self, id: u64, plan: Admitted) -> Result<ActionTransport> {
        match self {
            Self::Key { key, mut modifiers } => {
                if modifiers.is_empty() {
                    wayland::press_key_focused(&key)
                } else {
                    modifiers.push(key);
                    wayland::hotkey_focused(&modifiers)
                }
            }
            Self::Text { text, pacing } if pacing.is_batched() => wayland::type_text_focused(&text),
            Self::Text { text, pacing } => {
                wayland::type_text_focused_paced(&text, Duration::from_millis(pacing.delay_ms))
            }
            Self::Click {
                point,
                button,
                count,
            } => wayland::click_focused(point.aimed, count.try_into()?, button),
            Self::Drag {
                from,
                to,
                steps,
                button,
                duration_ms,
            } => wayland::drag(from.aimed, to.aimed, steps.try_into()?, duration_ms, button),
            Self::Scroll {
                point,
                direction,
                amount,
                by,
            } => wayland::scroll_at(
                id,
                point.map(|p| p.aimed),
                &direction,
                plan.wheel_ticks(amount, by),
            ),
            _ => bail!("foreground_unavailable: no shared delivery for this action"),
        }
    }

    pub(crate) fn desktop_keyboard(self, plan: Admitted) -> Result<ActionTransport> {
        anyhow::ensure!(
            matches!(self, Self::Key { .. } | Self::Text { .. }),
            "expected a keyboard command"
        );
        if plan.is_native() {
            return self.shared(0, plan);
        }
        match self {
            Self::Key { key, modifiers } => {
                let mods = modifiers.iter().map(String::as_str).collect::<Vec<_>>();
                super::send_key_xtest(&key, &mods)?;
            }
            Self::Text { text, pacing } => super::send_type_text_xtest_paced(&text, pacing)?,
            _ => unreachable!(),
        }
        Ok(ActionTransport::LinuxXTest)
    }
}

impl Admitted {
    /// The focus closure is reachable only after the planner produced a
    /// foreground permit. The injected seat never borrows the shared keyboard.
    pub(crate) fn send_window(
        self,
        pid: u32,
        id: u64,
        command: WindowCommand,
        focus: impl FnOnce() -> Result<()>,
    ) -> Result<ActionTransport> {
        match self.route {
            WindowInputRoute::CuaInject => command.inject(pid, id, self),
            WindowInputRoute::SharedForeground => self.foreground(pid, id, || {
                focus()?;
                command.shared(id, self)
            }),
            _ => bail!("no admitted native window route"),
        }
    }

    /// All window clicks and wheel actions share one physical dispatch. The
    /// tool has already tried any eligible accessibility action.
    pub(crate) async fn dispatch_pointer(
        self,
        args: &Value,
        pid: u32,
        id: u64,
        command: WindowCommand,
    ) -> ToolResult {
        if self.plugin() {
            return plugin_action(self, args, pid, id, command).await;
        }
        if let Some(refusal) = self.physical_refusal() {
            return refusal;
        }
        let (tool, summary, units) = match &command {
            WindowCommand::Click { point, count, .. } => {
                let (x, y) = point.local.xy();
                (
                    "click",
                    format!("Clicked at ({x:.1}, {y:.1}) × {count}."),
                    *count,
                )
            }
            WindowCommand::Scroll {
                direction,
                amount,
                by,
                point,
            } => {
                if self.injected() && point.is_none() {
                    return super::delivery::background_unavailable_error(
                        super::delivery::BackgroundUnavailable::FocusedInputOnly,
                    );
                }
                let ticks = self.wheel_ticks(*amount, *by);
                (
                    "scroll",
                    format!("Scrolled {direction} {ticks} ticks."),
                    ticks as usize,
                )
            }
            _ => return ToolResult::error("Expected a click or wheel action."),
        };
        match spawn_blocking_bounded(tool, foreground_budget(units), move || {
            self.send_window(pid, id, command, || Ok(()))
        })
        .await
        {
            Ok(Ok(sender)) => crate::interaction::sent(tool, args, sender, self.actual(), summary),
            Ok(Err(error)) => super::delivery::input_error_result(error),
            Err(error) => ToolResult::error(format!("Task error: {error}")),
        }
    }

    pub(crate) fn prepare_plugin(
        self,
        pid: u32,
        id: u64,
        command: WindowCommand,
    ) -> Result<PreparedPlugin, ToolResult> {
        if !self.plugin() || !plugin::enabled() {
            return Err(plugin_refusal(self, "Hyprland input plugin is unavailable"));
        }
        let aim = command
            .aim()
            .map_err(|error| plugin_refusal(self, error.to_string()))?;
        let command = plugin::Command::prepare(command)
            .map_err(|error| plugin_refusal(self, error.to_string()))?;
        Ok(PreparedPlugin {
            plan: self,
            target: (pid, id),
            aim,
            command,
        })
    }
}

/// Validation and text/wheel expansion run once, before an optional focus
/// request. Dispatch consumes the prepared sequence and its owner.
pub(crate) struct PreparedPlugin {
    plan: Admitted,
    target: (u32, u64),
    aim: Option<Aimed>,
    command: plugin::Command,
}
impl PreparedPlugin {
    pub(crate) fn start(
        self,
        args: &Value,
        started: Option<tokio::sync::oneshot::Sender<()>>,
    ) -> PluginDispatch {
        let Self {
            plan,
            target,
            aim,
            command,
        } = self;
        let owner = cursor_overlay::named_session_cursor_key(args);
        spawn_isolated_hyprland(args, move |cancellation| {
            if let Some(aim) = aim {
                aim.check_target(target.0, target.1)?;
            }
            plugin::execute(plan, owner, target, command, started, cancellation)
        })
        .map_err(|_| plugin_refusal(plan, "authenticated admitted lifecycle required"))
    }
    pub(crate) async fn dispatch(self, args: &Value) -> ToolResult {
        self.with_overlay(args, None::<std::future::Ready<()>>)
            .await
    }
    pub(crate) async fn with_overlay(
        self,
        args: &Value,
        overlay: Option<impl std::future::Future<Output = ()>>,
    ) -> ToolResult {
        let plan = self.plan;
        let (started, acknowledged) = tokio::sync::oneshot::channel();
        let started = overlay.as_ref().map(|_| started);
        let (_cancellation, mut dispatch) = match self.start(args, started) {
            Ok(dispatch) => dispatch,
            Err(refusal) => return refusal,
        };
        if let Some(overlay) = overlay {
            if acknowledged.await.is_ok() {
                let result = tokio::select! {
                    result=&mut dispatch=>result,
                    ()=overlay=>dispatch.await,
                };
                return plugin_outcome(plan, result, true);
            }
        }
        plugin_outcome(plan, dispatch.await, false)
    }
}

pub(crate) async fn plugin_action(
    plan: Admitted,
    args: &Value,
    pid: u32,
    xid: u64,
    command: WindowCommand,
) -> ToolResult {
    match plan.prepare_plugin(pid, xid, command) {
        Ok(prepared) => prepared.dispatch(args).await,
        Err(refusal) => refusal,
    }
}

fn plugin_outcome(
    plan: crate::interaction::Admitted,
    result: Result<anyhow::Result<Value>, tokio::task::JoinError>,
    started: bool,
) -> ToolResult {
    let result = result
        .unwrap_or_else(|error| Err(plugin::unknown_dispatch(error.into(), u32::from(started))));
    hyprland_input_result(result, plan.plugin_foreground())
}

type PluginDispatch = Result<
    (
        plugin::CancelOnDrop,
        tokio::task::JoinHandle<anyhow::Result<Value>>,
    ),
    ToolResult,
>;

fn spawn_isolated_hyprland(
    args: &Value,
    work: impl FnOnce(plugin::ActionCancellation) -> anyhow::Result<Value> + Send + 'static,
) -> PluginDispatch {
    use cua_driver_core::session;
    let owner = cursor_overlay::named_session_cursor_key(args)
        .ok_or_else(|| isolated_hyprland_refusal("authenticated lifecycle required"))?;
    let transport_owner = args
        .get("_transport_session_id")
        .and_then(Value::as_str)
        .unwrap_or(&owner);
    let snapshot = session::session_snapshot(&owner, transport_owner, std::time::Duration::ZERO)
        .ok_or_else(|| isolated_hyprland_refusal("admitted lifecycle required"))?;
    // Retain admission before spawning: aborting the async caller must not
    // complete session teardown while its native worker still owns input.
    let lifecycle = session::begin_session_dispatch(
        &owner,
        snapshot.public_label.as_deref(),
        transport_owner,
        snapshot.implicit,
        snapshot.transport,
        snapshot.client_kind,
    )
    .map_err(|refusal| isolated_hyprland_refusal(refusal.message()))?;
    let (guard, cancellation) = plugin::ActionCancellation::invocation();
    let dispatch = tokio::task::spawn_blocking(move || {
        let _lifecycle = lifecycle;
        work(cancellation)
    });
    Ok((guard, dispatch))
}

#[cfg(test)]
#[tokio::test]
async fn isolated_worker_retains_lifecycle_until_native_work_exits() {
    use cua_driver_core::session::{self, SessionClientKind, SessionTransport};
    let sid = "isolated-worker-lifecycle-test";
    let owner = "isolated-worker-transport-test";
    let caller = session::begin_session_dispatch(
        sid,
        None,
        owner,
        true,
        SessionTransport::McpStdio,
        SessionClientKind::Mcp,
    )
    .unwrap();
    let (started, ready) = tokio::sync::oneshot::channel();
    let (release, released) = std::sync::mpsc::channel();
    let (cancellation, dispatch) = spawn_isolated_hyprland(
        &serde_json::json!({"_session_id":sid,"_transport_session_id":owner}),
        move |_| {
            started.send(()).unwrap();
            released.recv().unwrap();
            Ok(serde_json::json!({"ok":true}))
        },
    )
    .unwrap();
    ready.await.unwrap();
    drop(cancellation);
    drop(caller);
    assert!(session::end_session_for_owner(sid, owner));
    assert!(session::is_session_ending(sid));
    assert!(!session::is_session_ended(sid));
    release.send(()).unwrap();
    dispatch.await.unwrap().unwrap();
    assert!(session::is_session_ended(sid));
}

pub(crate) struct WindowDrag {
    pub cursor: String,
    pub window: u64,
    pub button: u8,
    pub path: Vec<Point<WindowLocal, f64>>,
    pub steps: usize,
    pub duration_ms: u64,
}

/// Resolve every target before drawing a press or sending the first event.
pub(crate) enum ParallelDrags {
    Mpx(Vec<(String, super::VirtualPointerDrag)>),
    Injected(Vec<inject::InjectDrag>),
}

impl ParallelDrags {
    pub(crate) fn prepare(plan: Admitted, drags: Vec<WindowDrag>) -> Result<Self> {
        Self::validate(&drags, plan.route == WindowInputRoute::X11Background)?;
        match plan.route {
            WindowInputRoute::CuaInject => {
                let mut inputs = Vec::with_capacity(drags.len());
                for (idx, drag) in drags.into_iter().enumerate() {
                    inputs.push(inject::InjectDrag {
                        app_id: inject::target_for_window(drag.window)?,
                        idx,
                        x_button: drag.button.into(),
                        path: drag.path.into_iter().map(Point::xy).collect(),
                        steps: drag.steps,
                    });
                }
                Ok(Self::Injected(inputs))
            }
            WindowInputRoute::X11Background => {
                super::check_parallel_pointer_support()?;
                let mut inputs = Vec::with_capacity(drags.len());
                for drag in drags {
                    let rect = crate::layout::space::placement(drag.window)?;
                    let mut path = Vec::with_capacity(drag.path.len());
                    for (x, y) in drag.path.into_iter().map(Point::xy) {
                        let local = Point::<WindowLocal>::new(x.round() as i32, y.round() as i32);
                        path.push(local.logical(rect)?.xy());
                    }
                    inputs.push((drag.cursor, super::VirtualPointerDrag {
                        target_window: drag.window, button: drag.button, path,
                        duration_ms: drag.duration_ms, steps: drag.steps,
                    }));
                }
                Ok(Self::Mpx(inputs))
            }
            _ => bail!(
                "background_unavailable: parallel_mouse_drag needs the cua-compositor inject socket or X11."
            ),
        }
    }

    fn validate(drags: &[WindowDrag], named_pointers: bool) -> Result<()> {
        anyhow::ensure!(drags.len() >= 2, "expected at least two parallel drags");
        let mut cursors = std::collections::HashSet::new();
        for drag in drags {
            anyhow::ensure!(
                !named_pointers || (!drag.cursor.is_empty() && cursors.insert(&drag.cursor)),
                "each drag needs a distinct cursor session"
            );
            anyhow::ensure!(
                drag.window != 0
                    && drag.path.len() >= 2
                    && drag.path.iter().all(|p| {
                        let (x, y) = p.xy();
                        x.is_finite() && y.is_finite()
                    }),
                "invalid_drag_path"
            );
        }
        Ok(())
    }

    pub(crate) fn cursors(&self) -> &[(String, super::VirtualPointerDrag)] {
        match self {
            Self::Mpx(drags) => drags,
            Self::Injected(_) => &[],
        }
    }

    pub(crate) fn dispatch(self) -> Result<ActionTransport> {
        match self {
            Self::Mpx(drags) => super::send_parallel_virtual_pointer_drags(&drags)
                .map(|()| ActionTransport::LinuxX11MpxUinput),
            Self::Injected(drags) => {
                inject::parallel_drags(&drags).map(|()| ActionTransport::LinuxCuaCompositorInject)
            }
        }
    }
}

/// A cursor holds the sender selected at button-down until release. The
/// compositor may disappear while a hold exists. Never translate its handle
/// through a different display, and always release through the original seat.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum HeldPointer {
    X11(u64),
    Virtual(u64),
}
impl HeldPointer {
    pub(crate) fn check(self) -> anyhow::Result<()> {
        let (Self::X11(generation) | Self::Virtual(generation)) = self;
        anyhow::ensure!(
            crate::session::current().generation == generation,
            "window_identity_stale: desktop changed during hold"
        );
        Ok(())
    }
    fn native(self) -> bool {
        matches!(self, Self::Virtual(_))
    }
    pub(crate) fn result(self, tool: &str, args: &Value, result: ToolResult) -> ToolResult {
        let (sender, delivery) = match self {
            Self::X11(_) => (ActionTransport::LinuxXSendEvent, ActualDelivery::Background),
            Self::Virtual(_) => (
                ActionTransport::LinuxWaylandVirtualPointer,
                ActualDelivery::Foreground,
            ),
        };
        recorded(result, tool, args, sender, delivery)
    }
}

#[derive(Clone, Debug)]
pub struct MouseHoldState {
    pub(crate) source: HeldPointer,
    pub pid: u32,
    pub xid: u64,
    pub button: u8,
    pub x: f64,
    pub y: f64,
}
impl MouseHoldState {
    pub(crate) fn release_for_session(&self, cursor: &str) -> anyhow::Result<()> {
        if self.source.native() {
            crate::wayland::persistent_vptr::release_at_session_end(cursor, self.button)
        } else if self.source.check().is_ok() && crate::inventory::exact(self.pid, self.xid).is_ok()
        {
            crate::input::send_button_up(
                self.xid,
                self.x.round() as i32,
                self.y.round() as i32,
                self.button,
            )
        } else {
            // The X11 client is gone. A re-used handle cannot receive this release.
            Ok(())
        }
    }
}

impl HeldPointer {
    pub(crate) fn select(plan: Admitted) -> Result<Self, ToolResult> {
        let session = crate::session::current();
        if !plan.is_native() {
            return Ok(Self::X11(session.generation));
        }
        if plan.delivery() == super::delivery::DeliveryMode::BackgroundStrict {
            return Err(super::delivery::background_unavailable_error(
                super::delivery::BackgroundUnavailable::FocusedInputOnly,
            ));
        }
        if session.unproven().is_some() || !session.supports("zwlr_virtual_pointer_manager_v1") {
            return Err(ToolResult::error(
                "Holding a button requires a virtual pointer on this compositor.",
            )
            .with_structured(
                serde_json::json!({"code":"foreground_unavailable","effect":"none"}),
            ));
        }
        Ok(Self::Virtual(session.generation))
    }

    pub(crate) fn release_orphan(cursor: &str) -> Result<Option<Self>> {
        let released = wayland::persistent_vptr::release_unrecorded(cursor)?;
        Ok(released.then(|| Self::Virtual(crate::session::current().generation)))
    }
}

pub(crate) enum Motion {
    Moved,
    Released(anyhow::Error),
}

impl MouseHoldState {
    /// Publish the hold inside the worker, before it releases the desktop
    /// lease. A caller disappearing between the press and its reply must not
    /// leave a second call free to overwrite an unreleased hold.
    pub(crate) fn press(&self, plan: Admitted, cursor: &str, record: impl FnOnce()) -> Result<()> {
        self.source.check()?;
        let (x, y) = (self.x.round() as i32, self.y.round() as i32);
        match self.source {
            HeldPointer::X11(_) => {
                crate::inventory::exact(self.pid, self.xid)?;
                Self::press_and_record(
                    || super::send_button_down(self.xid, x, y, self.button),
                    record,
                )
            }
            HeldPointer::Virtual(_) => {
                let aimed = Aimed::for_owner(self.pid, self.xid, x, y)?;
                let press = || {
                    wayland::persistent_vptr::press(cursor, self.xid, aimed, self.button, record)
                };
                if plan.delivery().is_foreground() {
                    plan.foreground(self.pid, self.xid, press)
                } else {
                    aimed.holds()?;
                    press()
                }
            }
        }
    }
    fn press_and_record(press: impl FnOnce() -> Result<()>, record: impl FnOnce()) -> Result<()> {
        press()?;
        record();
        Ok(())
    }

    pub(crate) fn move_to(&self, cursor: &str, x: i32, y: i32) -> Result<Motion> {
        self.source.check()?;
        match self.source {
            HeldPointer::X11(_) => {
                crate::inventory::exact(self.pid, self.xid)?;
                super::send_motion(self.xid, x, y, Some(self.button))?
            }
            HeldPointer::Virtual(_) => {
                let at = Aimed::for_owner(self.pid, self.xid, x, y)?;
                match wayland::persistent_vptr::move_to(cursor, at) {
                    Err(error) if error.is::<wayland::persistent_vptr::HeldPointerEnded>() => {
                        return Ok(Motion::Released(error))
                    }
                    result => result?,
                }
            }
        }
        Ok(Motion::Moved)
    }

    pub(crate) fn release(&self, cursor: &str, x: i32, y: i32) -> Result<()> {
        match self.source {
            HeldPointer::X11(_) => {
                self.source.check()?;
                crate::inventory::exact(self.pid, self.xid)?;
                super::send_button_up(self.xid, x, y, self.button)
            }
            HeldPointer::Virtual(_) => wayland::persistent_vptr::release(cursor, self.button),
        }
    }
}

pub(crate) fn retire_session(cursor: &str) -> Result<()> {
    HeldPointer::release_orphan(cursor)?;
    super::forget_master_pointer(cursor);
    plugin::cleanup_session(cursor);
    Ok(())
}

#[cfg(test)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancelled_press_commits_before_the_next_task_gets_the_desktop() {
    use cua_driver_core::tool::DesktopCall;
    use std::sync::atomic::{AtomicBool, Ordering};
    let held = Arc::new(AtomicBool::new(false));
    let observed = held.clone();
    let (ready, started) = tokio::sync::oneshot::channel();
    let (end, resume) = std::sync::mpsc::channel();
    let call = DesktopCall::acquire().await.unwrap();
    let task = tokio::spawn(async move {
        call.scope(spawn_blocking_bounded(
            "hold",
            foreground_budget(0),
            move || {
                MouseHoldState::press_and_record(
                    || {
                        ready.send(()).unwrap();
                        resume.recv().unwrap();
                        Ok(())
                    },
                    || held.store(true, Ordering::Release),
                )
            },
        ))
        .await
    });
    started.await.unwrap();
    task.abort();
    let _ = task.await;
    end.send(()).unwrap();
    let _next = DesktopCall::acquire().await.unwrap();
    assert!(observed.load(Ordering::Acquire));
}

/// A lease may exist without a cursor renderer or a public session label.
pub(crate) fn retire_runtime(
    prefix: &str,
    holds: &Mutex<std::collections::HashMap<String, MouseHoldState>>,
) {
    let cursors: Vec<_> = lock(holds)
        .keys()
        .filter(|id| id.starts_with(prefix))
        .cloned()
        .collect();
    for id in cursors {
        let hold = lock(holds).remove(&id);
        if let Some(hold) = hold {
            let _ = hold.release_for_session(&id);
        }
        let _ = retire_session(&id);
    }
    plugin::cleanup_runtime(prefix);
}

/// Upper bound for one foreground input transaction: focus confirmation plus
/// the injection itself. Typing sleeps per character, so scale with `chars`.
pub(crate) fn foreground_budget(chars: usize) -> Duration {
    Duration::from_millis(12_000 + (chars as u64) * 40)
}

/// The budget of a `type_text` call that types `chars` characters. niri's
/// keyboard gives itself its own deadline, which starts once the window is
/// focused and stops the call with how far it got; the call allows that
/// plus the foreground setup, so that deadline ends it first.
fn typing_budget(chars: usize, niri: bool) -> Duration {
    let budget = foreground_budget(chars);
    if niri {
        budget.max(foreground_budget(0) + crate::wayland::niri_keyboard_budget(chars))
    } else {
        budget
    }
}

/// The budget of a `type_text` call that types `text`, whichever input route it
/// takes. libei text with line breaks takes time between its parts.
pub(crate) fn text_typing_budget(text: &str) -> Duration {
    typing_budget(
        text.chars().count(),
        crate::session::native_is(crate::session::Compositor::Niri),
    ) + crate::wayland::text_pacing(text)
}

#[cfg(test)]
#[test]
fn niri_typing_outlasts_the_keyboard_deadline() {
    // niri's keyboard allows itself a deadline per key and reports how far
    // it got when that passes. A call budget that ran out first would cut
    // the text off with a bare timeout, and a retry would type its start
    // again.
    for chars in [0, 1, 150, 1_000, 100_000] {
        assert!(
            typing_budget(chars, true) > crate::wayland::niri_keyboard_budget(chars),
            "{chars} characters"
        );
        assert_eq!(typing_budget(chars, false), foreground_budget(chars));
    }
}

/// One tool call: its deadline, whether its caller stopped waiting, and
/// the desktop lease of the task that started it.
pub struct Action {
    runtime: Arc<crate::session::LinuxRuntime>,
    deadline: Instant,
    phase: Mutex<ActionPhase>,
    /// Held across each admitted send, so [`Action::abandon`] can wait for
    /// one under way after shutting the fenced sockets under `phase`.
    sending: Mutex<()>,
    watch: Dispatch,
}

enum ActionPhase {
    /// The caller is waiting; these sockets are shut if it stops.
    Active(Vec<OwnedFd>),
    /// The caller stopped waiting and every fenced socket is shut.
    Abandoned,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Action {
    pub fn new(budget: Duration) -> Arc<Self> {
        Arc::new(Self {
            runtime: crate::session::runtime(),
            deadline: Instant::now() + budget,
            phase: Mutex::new(ActionPhase::Active(Vec::new())),
            sending: Mutex::new(()),
            watch: Dispatch::current(),
        })
    }

    pub fn deadline(&self) -> Instant {
        self.deadline
    }

    /// Run `send`, which hands input events to the compositor, unless the
    /// call is past its deadline or abandoned. [`Action::abandon`] waits for
    /// a `send` under way, so nothing goes out once it has returned. `send`
    /// must not block: queue the events and flush them, then wait for the
    /// compositor outside.
    pub fn admit<T>(&self, send: impl FnOnce() -> T) -> Result<T> {
        self.queue(|| {
            self.watch.admit()?;
            Ok(send())
        })?
    }

    fn queue<T>(&self, send: impl FnOnce() -> T) -> Result<T> {
        let _sending = lock(&self.sending);
        if self.is_abandoned() || Instant::now() >= self.deadline {
            bail!(
                "{}: the call ran out of time, so no further input was sent",
                super::foreground::CODE_TIMEOUT
            );
        }
        if self.runtime.session.native().is_some() {
            anyhow::ensure!(
                self.runtime.session.generation == crate::session::current().generation,
                "window_identity_stale"
            );
            self.runtime.admit_input()?;
        }
        self.watch.check()?;
        Ok(send())
    }

    /// The caller stopped waiting: refuse every later [`Action::admit`].
    pub fn abandon(&self) {
        let mut phase = lock(&self.phase);
        if let ActionPhase::Active(fenced) = &*phase {
            fenced.iter().for_each(shut_down);
        }
        *phase = ActionPhase::Abandoned;
        drop(phase);
        drop(lock(&self.sending));
    }

    /// Whether the caller stopped waiting, so fenced sockets are shut.
    pub fn is_abandoned(&self) -> bool {
        matches!(*lock(&self.phase), ActionPhase::Abandoned)
    }

    /// Shut `socket` down once this action is abandoned, before waiting for a
    /// send under way, so nothing queued on it is written later.
    pub fn fence(&self, socket: impl AsFd) -> std::io::Result<()> {
        let socket = socket.as_fd().try_clone_to_owned()?;
        match &mut *lock(&self.phase) {
            ActionPhase::Active(fenced) => fenced.push(socket),
            ActionPhase::Abandoned => shut_down(&socket),
        }
        Ok(())
    }

    /// Abandon this action when the returned guard drops. Hold it where the
    /// caller waits, so a caller that is itself dropped (a cancelled future)
    /// abandons the action as one that timed out does.
    pub fn abandon_on_drop(self: &Arc<Self>) -> AbandonOnDrop {
        AbandonOnDrop(self.clone())
    }
}

fn shut_down(socket: &OwnedFd) {
    unsafe { libc::shutdown(socket.as_raw_fd(), libc::SHUT_RDWR) };
}

/// Abandons its [`Action`] when dropped; see [`Action::abandon_on_drop`].
pub struct AbandonOnDrop(Arc<Action>);

impl Drop for AbandonOnDrop {
    fn drop(&mut self) {
        self.0.abandon();
    }
}

thread_local! {
    static CURRENT: RefCell<Option<Arc<Action>>> = const { RefCell::new(None) };
}

/// The action bound to this thread, if its worker was started for one.
pub fn current() -> Option<Arc<Action>> {
    CURRENT.with(|current| current.borrow().clone())
}

/// Restores the previous binding when dropped.
pub struct Bound(Option<Arc<Action>>);

impl Drop for Bound {
    fn drop(&mut self) {
        let previous = self.0.take();
        CURRENT.with(|current| *current.borrow_mut() = previous);
    }
}

/// Bind `action` to this thread for the input routes it runs.
pub fn bind(action: Arc<Action>) -> Bound {
    Bound(CURRENT.with(|current| current.replace(Some(action))))
}

/// Admit `send` under the action bound to this thread; with none, run it.
pub fn admit<T>(send: impl FnOnce() -> T) -> Result<T> {
    match current() {
        Some(action) => action.admit(send),
        None => {
            Dispatch::current().admit()?;
            Ok(send())
        }
    }
}

/// Changing focus is subject to cancellation too, but does not count as
/// native input or require the as-yet-unconfirmed target proof.
pub(crate) fn activate<T>(send: impl FnOnce() -> T) -> Result<T> {
    match current() {
        Some(action) => action.queue(send),
        None => {
            Dispatch::current().check()?;
            Ok(send())
        }
    }
}

/// Fence `socket` under the action bound to this thread; with none, do nothing.
pub fn fence(socket: impl AsFd) -> std::io::Result<()> {
    current().map_or(Ok(()), |action| action.fence(socket))
}

/// `spawn_blocking` with a hard deadline. A wedged X server (or a client
/// holding a server grab) must surface as a structured `foreground_timeout`
/// error instead of a tool call that never returns. The blocking task is not
/// cancellable; it is left to finish (or leak) on the blocking pool, with its
/// [`Action`] abandoned so its input routes send nothing more. The action
/// keeps the call's desktop lease, so the next desktop action waits until
/// the worker has stopped. Started from a thread already bound to an action, the worker
/// runs under that action, within what is left of its deadline, and its
/// timeout abandons that action too.
pub async fn spawn_blocking_bounded<T: Send + 'static>(
    label: &'static str,
    budget: Duration,
    f: impl FnOnce() -> Result<T> + Send + 'static,
) -> std::result::Result<Result<T>, tokio::task::JoinError> {
    let outer = current();
    let action = outer.clone().unwrap_or_else(|| Action::new(budget));
    let budget = budget.min(action.deadline.saturating_duration_since(Instant::now()));
    let _abandon = outer.is_none().then(|| action.abandon_on_drop());
    let worker = {
        let action = action.clone();
        move || {
            let _bound = bind(action.clone());
            action.watch.run(f)
        }
    };
    match tokio::time::timeout(budget, tokio::task::spawn_blocking(worker)).await {
        Ok(joined) => joined,
        Err(_elapsed) => {
            action.abandon();
            Ok(Err(anyhow::anyhow!(
                "{}: {label} did not complete within {budget:?}; the X server or the target \
                 application may be wedged. Take a screenshot before retrying",
                super::foreground::CODE_TIMEOUT
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_later_drag_stops_the_entire_batch_before_device_acquisition() {
        let drag = |cursor: &str| WindowDrag {
            cursor: cursor.into(),
            window: 7,
            button: 1,
            steps: 2,
            duration_ms: 10,
            path: vec![Point::new(0., 0.), Point::new(2., 3.)],
        };
        let mut drags = [drag("first"), drag("second")];
        ParallelDrags::validate(&drags, true).unwrap();
        drags[1].cursor = "first".into();
        assert!(ParallelDrags::validate(&drags, true).is_err());
        ParallelDrags::validate(&drags, false).unwrap();
        drags[1].path[1] = Point::new(f64::NAN, 1.);
        assert!(ParallelDrags::validate(&drags, false).is_err());
        drags[1].path.pop();
        assert!(ParallelDrags::validate(&drags, false).is_err());
    }

    #[tokio::test]
    async fn x11_workers_keep_the_observer_and_step_role() {
        use cua_driver_core::step_pacing::{scope, StepPacing, BATCH_REPORT_WINDOW};
        use cua_driver_core::window_observation::with_observer;
        let worker = || async {
            spawn_blocking_bounded("observe", Duration::from_secs(3), || {
                let timeout = Duration::from_millis(800);
                Ok(Dispatch::current().report_budget(timeout, timeout))
            })
            .await
            .unwrap()
            .unwrap()
        };
        let watched = with_observer(scope(StepPacing::Single, worker())).await;
        assert_eq!(watched, BATCH_REPORT_WINDOW);
        assert_eq!(scope(StepPacing::Batched, worker()).await, watched);
        assert_eq!(worker().await, Duration::from_millis(800));
    }

    #[test]
    fn an_abandoned_or_expired_action_admits_nothing() {
        let action = Action::new(Duration::from_secs(60));
        assert_eq!(action.admit(|| 1).unwrap(), 1);
        action.abandon();
        let refused = action.admit(|| panic!("sent after abandon")).unwrap_err();
        assert_eq!(
            crate::input::foreground::error_code(&refused),
            Some(crate::input::foreground::CODE_TIMEOUT)
        );

        let expired = Action::new(Duration::ZERO);
        expired
            .admit(|| panic!("sent after the deadline"))
            .unwrap_err();
    }

    #[test]
    fn abandon_waits_for_a_send_under_way() {
        let action = Action::new(Duration::from_secs(60));
        let (started, sending) = std::sync::mpsc::channel();
        let worker = {
            let action = action.clone();
            std::thread::spawn(move || {
                action
                    .admit(|| {
                        started.send(()).unwrap();
                        std::thread::sleep(Duration::from_millis(200));
                        Instant::now()
                    })
                    .unwrap()
            })
        };
        sending.recv().unwrap();
        action.abandon();
        let abandoned_at = Instant::now();
        assert!(worker.join().unwrap() <= abandoned_at);
    }

    #[test]
    fn once_an_action_reads_abandoned_it_admits_nothing() {
        // The window this guards is a race, so take it many times.
        for _ in 0..50 {
            let action = Action::new(Duration::from_secs(60));
            let abandoner = action
                .admit(|| {
                    let abandoner = {
                        let action = action.clone();
                        std::thread::spawn(move || action.abandon())
                    };
                    while !action.is_abandoned() {
                        std::thread::yield_now();
                    }
                    abandoner
                })
                .unwrap();
            action
                .admit(|| panic!("sent after the action read abandoned"))
                .unwrap_err();
            abandoner.join().unwrap();
        }
    }

    #[test]
    fn abandoned_reads_true_only_once_fenced_sockets_are_shut() {
        use std::io::Write;
        for _ in 0..50 {
            let (mut socket, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
            let action = Action::new(Duration::from_secs(60));
            action.fence(&socket).unwrap();
            let abandoner = {
                let action = action.clone();
                std::thread::spawn(move || action.abandon())
            };
            while !action.is_abandoned() {
                std::thread::yield_now();
            }
            assert!(socket.write_all(b"late").is_err());
            abandoner.join().unwrap();
        }
    }

    #[test]
    fn abandon_shuts_a_fenced_socket_without_waiting_for_a_wedged_send() {
        use std::io::Write;
        let (mut socket, peer) = std::os::unix::net::UnixStream::pair().unwrap();
        let action = Action::new(Duration::from_secs(60));
        action.fence(&socket).unwrap();
        let (started, sending) = std::sync::mpsc::channel();
        let worker = {
            let action = action.clone();
            std::thread::spawn(move || {
                action.admit(|| {
                    started.send(()).unwrap();
                    loop {
                        if let Err(error) = socket.write_all(&[0; 65536]) {
                            return error;
                        }
                    }
                })
            })
        };
        sending.recv().unwrap();
        let abandoning = Instant::now();
        action.abandon();
        assert!(abandoning.elapsed() < Duration::from_secs(5));
        assert!(worker.join().unwrap().is_ok());
        drop(peer);
    }

    #[test]
    fn a_socket_fenced_after_abandon_is_shut_at_once() {
        use std::io::{Read, Write};
        let (mut socket, mut peer) = std::os::unix::net::UnixStream::pair().unwrap();
        let action = Action::new(Duration::from_secs(60));
        action.abandon();
        action.fence(&socket).unwrap();
        assert!(socket.write_all(b"late").is_err());
        assert_eq!(peer.read(&mut [0; 4]).unwrap(), 0);
    }

    fn sending_worker(sent: Arc<std::sync::atomic::AtomicUsize>) -> impl FnOnce() -> Result<()> {
        move || {
            for _ in 0..50 {
                admit(|| sent.fetch_add(1, std::sync::atomic::Ordering::SeqCst))?;
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok(())
        }
    }

    #[tokio::test]
    async fn a_timed_out_input_worker_sends_nothing_more() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let sent = Arc::new(AtomicUsize::new(0));
        let result = spawn_blocking_bounded(
            "test input",
            Duration::from_millis(100),
            sending_worker(sent.clone()),
        )
        .await
        .unwrap();
        assert!(result.is_err());
        let at_timeout = sent.load(Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(sent.load(Ordering::SeqCst), at_timeout);
    }

    #[tokio::test]
    async fn an_input_worker_whose_caller_was_dropped_sends_nothing_more() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let sent = Arc::new(AtomicUsize::new(0));
        let call = spawn_blocking_bounded(
            "test input",
            Duration::from_secs(60),
            sending_worker(sent.clone()),
        );
        assert!(tokio::time::timeout(Duration::from_millis(100), call)
            .await
            .is_err());
        let at_drop = sent.load(Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(sent.load(Ordering::SeqCst) <= at_drop + 1);
    }

    #[test]
    fn a_nested_worker_keeps_the_outer_deadline_and_its_timeout_ends_the_outer_call() {
        let outer = Action::new(Duration::from_millis(100));
        let _bound = bind(outer.clone());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let started = Instant::now();
        let inner = runtime
            .block_on(spawn_blocking_bounded(
                "inner",
                Duration::from_secs(60),
                || {
                    std::thread::sleep(Duration::from_millis(400));
                    Ok(())
                },
            ))
            .unwrap();
        assert!(inner.is_err());
        assert!(started.elapsed() < Duration::from_secs(5));
        admit(|| panic!("the outer call sent after its inner worker timed out")).unwrap_err();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cleanup_that_outlives_a_timed_out_worker_ends_before_the_next_call() {
        use cua_driver_core::tool::DesktopCall;
        let events = Arc::new(Mutex::new(Vec::new()));
        let cleanup = Arc::new(Mutex::new(None));
        let call_1 = {
            let events = events.clone();
            let cleanup = cleanup.clone();
            DesktopCall::acquire()
                .await
                .unwrap()
                .scope(spawn_blocking_bounded(
                    "call 1",
                    Duration::from_millis(50),
                    move || {
                        std::thread::sleep(Duration::from_millis(100));
                        let action = current().unwrap();
                        *cleanup.lock().unwrap() = Some(std::thread::spawn(move || {
                            let _desktop = action;
                            std::thread::sleep(Duration::from_millis(300));
                            events.lock().unwrap().push("call 1 released its press");
                        }));
                        Ok(())
                    },
                ))
                .await
                .unwrap()
        };
        assert!(call_1.is_err());
        DesktopCall::acquire()
            .await
            .unwrap()
            .scope(async { events.lock().unwrap().push("call 2 pressed") })
            .await;
        if let Some(cleanup) = cleanup.lock().unwrap().take() {
            cleanup.join().unwrap();
        }
        assert_eq!(
            *events.lock().unwrap(),
            ["call 1 released its press", "call 2 pressed"]
        );
    }

    #[test]
    fn a_nested_worker_shares_the_outer_action() {
        let outer = Action::new(Duration::from_secs(60));
        let _bound = bind(outer.clone());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let inner = runtime
            .block_on(spawn_blocking_bounded(
                "inner",
                Duration::from_secs(60),
                || Ok(current().unwrap()),
            ))
            .unwrap()
            .unwrap();
        assert!(Arc::ptr_eq(&inner, &outer));
        assert_eq!(admit(|| 1).unwrap(), 1);
    }
}
