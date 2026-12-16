// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! One X11 subscription for a live view. Damage wakes the ordinary authorized
//! capture path. No pixels are read here. The background guard also covers
//! dialogs mapped after a native action returned, while the model is thinking.

use super::{FocusSnapshot, X};
use anyhow::{bail, ensure, Context, Result};
use std::os::fd::{AsRawFd, RawFd};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::io::unix::AsyncFd;
use tokio::sync::{broadcast, watch};
use x11rb::connection::Connection;
use x11rb::protocol::composite::{ConnectionExt as _, Redirect};
use x11rb::protocol::damage::{ConnectionExt as _, ReportLevel};
use x11rb::protocol::xfixes::ConnectionExt as _;
use x11rb::protocol::xproto::{
    ChangeWindowAttributesAux, ClientMessageEvent, ConnectionExt as _, EventMask, Rectangle,
    StackMode, Window,
};
use x11rb::protocol::Event;

// Only an admitted background delivery can arm a correction. An observation,
// malformed program or policy refusal must never move a window.
type Delivery = (u32, Instant, FocusSnapshot);
static DELIVERIES: LazyLock<broadcast::Sender<Delivery>> =
    LazyLock::new(|| broadcast::channel(4).0);

// The dedicated stdio process admits exactly one actor. Platform tools
// may run on a different task from the SDK caller. Keep the constraint
// active across that handoff, including while the agent cursor glides.
struct Scope {
    pid: u32,
    action: Mutex<Option<Dispatch>>,
}

#[derive(Clone)]
struct Dispatch {
    window: u64,
    observed: bool,
    keys: Option<(KeyRun, bool)>,
}

// A sequence of navigation keys is one edit. Preserve the original focus
// across SDK calls, but still check each boundary and every stroke. The
// final key pays the settle watch. A broken plan owes the same cleanup.
#[derive(Clone, Default)]
pub struct KeyRun(Arc<Mutex<Pending>>);

#[derive(Default)]
struct Pending(Option<(u32, FocusSnapshot)>);

impl Drop for Pending {
    fn drop(&mut self) {
        if let Some((pid, before)) = self.0.take() {
            let _ = before.restore_if_changed(Some(pid));
        }
    }
}

impl FocusSnapshot {
    /// A WM can temporarily clear _NET_ACTIVE_WINDOW while transferring
    /// keyboard focus to a new top-level. Wait only if the target has the
    /// keyboard. Never activate the saved window on an indeterminate read.
    pub(super) fn private_restore_allowed(&self, x: &X, pid: u32, deadline: Instant) -> bool {
        let until = deadline.min(Instant::now() + super::RESTORE_POLL);
        let belongs = |before, now: Option<Window>| {
            before == now || now.and_then(|w| x.owner_pid(w)) == Some(pid)
        };
        loop {
            let (focus, _) = x.core_focus();
            let active = x.active_window();
            if !belongs(self.stacking_top, x.stacking_top())
                || (focus > 1 && !belongs(Some(self.core_focus), Some(focus)))
                || self
                    .active
                    .is_some_and(|w| !x.window_viewable(w) || x.owner_pid(w) != self.previous_owner)
            {
                return false;
            }
            if active.is_some() || self.active.is_none() {
                return belongs(self.active, active);
            }
            if focus <= 1 || x.owner_pid(focus) != Some(pid) || Instant::now() >= until {
                return false;
            }
            std::thread::sleep(Duration::from_millis(4));
        }
    }
}

pub(super) fn private_edit<T>(pid: u32, body: impl FnOnce() -> Result<T>) -> Result<T> {
    let (keys, more) = LIVE
        .get()
        .filter(|s| s.pid == pid)
        .and_then(|s| {
            s.action
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()?
                .keys
                .clone()
        })
        .unwrap_or_default();
    let mut pending = keys.0.lock().unwrap_or_else(|e| e.into_inner());
    let before = FocusSnapshot::capture().context("cannot guard private edit")?;
    if let Some((_, previous)) = &pending.0 {
        ensure!(previous == &before, "desktop changed between keys");
    }
    background_delivery(pid, &before);
    let result = body();
    // An unavailable AT-SPI route issued no input. Leave settling to
    // the fallback. The original guard remains armed across that handoff.
    let sent = !matches!(&result, Err(e) if crate::atspi::native::is_no_value_route(e));
    let settle = sent && (!more || result.is_err());
    let report = before.restore_if_changed_opts(Some(pid), settle);
    if settle || report.changed {
        pending.0 = None;
    } else if sent {
        pending.0 = Some((pid, before));
    }
    // The target can open its own dialog while it already owns focus.
    // The live host observes that window change at the action boundary.
    if report.changed && report.outcome() != Some("same_app_dialog") {
        // Element activation must not fall back to another click after a
        // dispatch. This also covers a failure after a partial gesture.
        return Err(crate::atspi::InputMayHaveLanded(format!(
            "Desktop changed during private input (focus_outcome={}). Input may have landed. Inspect the new view before continuing.",
            report.outcome().unwrap_or("unknown"),
        )).into());
    }
    result
}

static LIVE: OnceLock<Scope> = OnceLock::new();

/// Installed by the host at startup. Tool arguments and named sessions
/// cannot change the scope or opt an ordinary client into live behavior.
pub fn dedicate_to(pid: u32) -> Result<()> {
    ensure!(pid != 0, "missing live target");
    ensure!(
        LIVE.set(Scope {
            pid,
            action: Mutex::new(None),
        })
        .is_ok(),
        "live target already configured"
    );
    Ok(())
}

pub(crate) fn window_only() -> bool {
    LIVE.get().is_some()
}

#[must_use = "the live grant must outlive the SDK call"]
pub struct ActionWindow(&'static Scope);

pub fn for_window(
    pid: u32,
    window: u64,
    observed: bool,
    keys: Option<(&KeyRun, bool)>,
) -> Result<ActionWindow> {
    let scope = LIVE.get().context("missing live target")?;
    ensure!(scope.pid == pid, "live target changed");
    let mut active = scope.action.lock().unwrap_or_else(|e| e.into_inner());
    ensure!(active.is_none(), "another live dispatch is in progress");
    *active = Some(Dispatch {
        window,
        observed,
        keys: keys.map(|(run, more)| (run.clone(), more)),
    });
    Ok(ActionWindow(scope))
}

/// Only the exact transaction the live host is following may hand off
/// post-action observation. An app's other windows keep the full watch.
pub(crate) fn observing(pid: Option<u32>, window: Window) -> bool {
    pid.and_then(|pid| dispatch(pid, u64::from(window)))
        .is_some_and(|d| d.observed)
}

fn dispatch(pid: u32, window: u64) -> Option<Dispatch> {
    let scope = LIVE.get().filter(|s| s.pid == pid)?;
    let current = scope
        .action
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    current.filter(|d| d.window == window)
}

pub(crate) fn active(pid: u32, window: u64) -> bool {
    dispatch(pid, window).is_some()
}

impl Drop for ActionWindow {
    fn drop(&mut self) {
        // A cancelled SDK call can still have a worker in the cursor glide.
        *self.0.action.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

/// AT-SPI and independent devices may address a window behind a modal.
/// Recheck after cursor motion and before direct delivery. A transient
/// may belong to a portal or another process, so follow its parent.
pub(crate) async fn before_direct_input(pid: u32, window: Option<u64>) -> Result<()> {
    if !window_only() {
        return Ok(());
    }
    let window = window.context("missing live input window")?;
    ensure!(
        active(pid, window),
        "live input target changed or dispatch ended"
    );
    let target = Window::try_from(window)?;
    crate::input::action::spawn_blocking_bounded(
        "live input check",
        Duration::from_secs(1),
        move || {
            let x = X::open()?;
            let clients = x.client_list();
            ensure!(
                clients.contains(&target)
                    && x.window_pid(target) == Some(pid)
                    && x.window_viewable(target),
                "cannot verify live input window"
            );
            ensure!(
                !clients.into_iter().any(|id| id != target
                    && x.transient_of(id, target)
                    && x.window_viewable(id)
                    && crate::x11::window_is_modal(id.into())),
                "a modal dialog blocks the live input window"
            );
            Ok(())
        },
    )
    .await?
}

// Direct AT-SPI edits do not normally run the input focus guard. They can
// still cause an application to open a delayed dialog after returning.
pub(crate) fn before_edit(pid: u32) {
    if DELIVERIES.receiver_count() != 0 {
        if let Some(before) = FocusSnapshot::capture() {
            background_delivery(pid, &before);
        }
    }
}

pub(super) fn background_delivery(pid: u32, before: &FocusSnapshot) {
    if DELIVERIES.receiver_count() != 0 {
        let _ = DELIVERIES.send((pid, Instant::now(), before.clone()));
    }
}

struct Socket(X);

impl AsRawFd for Socket {
    fn as_raw_fd(&self) -> RawFd {
        self.0.conn.stream().as_raw_fd()
    }
}

/// Dropping the connection destroys the damage object and releases the
/// automatic backing store. No input selection or manual compositing.
pub struct WindowWatch {
    fd: AsyncFd<Socket>,
    target: Window,
    pid: u32,
    damage: u32,
    size: (u16, u16),
    restack: u32,
}

impl WindowWatch {
    pub async fn open(pid: u32, window: u64, background: bool) -> Result<Self> {
        ensure!(
            crate::desktop::desktop() == crate::desktop::Desktop::X11,
            "requires native X11"
        );
        let target = Window::try_from(window)?;
        let x = X::open()?;
        x.conn.damage_query_version(1, 1)?.reply()?;
        let damage = x.conn.generate_id()?;
        x.conn
            .change_window_attributes(
                target,
                &ChangeWindowAttributesAux::new()
                    .event_mask(EventMask::STRUCTURE_NOTIFY | EventMask::PROPERTY_CHANGE),
            )?
            .check()?;
        ensure!(
            x.window_pid(target) == Some(pid) && x.window_viewable(target),
            "live window unavailable"
        );
        // Subscribe *before* redirect. The initial damage region gives
        // us the pixels already visible in the window. Composite allocates
        // a backing pixmap but an obscured client may need an Expose and a
        // repaint to actually populate the missing parts.
        x.conn.composite_query_version(0, 4)?.reply()?;
        x.conn.xfixes_query_version(2, 0)?.reply()?;
        let geom = x.conn.get_geometry(target)?.reply()?;
        let subscribe = x
            .conn
            .damage_create(damage, target, ReportLevel::NON_EMPTY)?;
        let redirect = x
            .conn
            .composite_redirect_window(target, Redirect::AUTOMATIC)?;
        subscribe.check()?;
        redirect.check()?;
        let mut restack = 0;
        if background {
            let supported = x.conn.intern_atom(true, b"_NET_SUPPORTED")?.reply()?.atom;
            let request = x
                .conn
                .intern_atom(true, b"_NET_RESTACK_WINDOW")?
                .reply()?
                .atom;
            if supported != 0
                && request != 0
                && x.window_property(x.root, supported, 4096)
                    .contains(&request)
            {
                x.conn
                    .change_window_attributes(
                        x.root,
                        &ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE),
                    )?
                    .check()?;
                restack = request;
            }
        }
        let feed = Self {
            fd: AsyncFd::new(Socket(x))?,
            target,
            pid,
            damage,
            size: (geom.width, geom.height),
            restack,
        };
        tokio::time::timeout(Duration::from_millis(750), feed.await_backing())
            .await
            .context("window did not repaint its hidden area")??;
        Ok(feed)
    }

    // Subtract actual server-reported updates from the window rectangle.
    // One paint in a corner is not evidence the rest is safe to return.
    // If the app is suspended, never publish the incomplete image.
    async fn await_backing(&self) -> Result<()> {
        let x = &self.fd.get_ref().0;
        let c = &x.conn;
        let pending = c.generate_id()?;
        let parts = c.generate_id()?;
        let (width, height) = self.size;
        c.xfixes_create_region(
            pending,
            &[Rectangle {
                x: 0,
                y: 0,
                width,
                height,
            }],
        )?
        .check()?;
        c.xfixes_create_region(parts, &[])?.check()?;
        loop {
            c.damage_subtract(self.damage, x11rb::NONE, parts)?
                .check()?;
            c.xfixes_subtract_region(pending, parts, pending)?.check()?;
            if c.xfixes_fetch_region(pending)?
                .reply()?
                .rectangles
                .is_empty()
            {
                c.xfixes_destroy_region(pending)?;
                c.xfixes_destroy_region(parts)?;
                let g = c.get_geometry(self.target)?.reply()?;
                ensure!(
                    self.size == (g.width, g.height)
                        && x.window_viewable(self.target)
                        && x.window_pid(self.target) == Some(self.pid),
                    "window changed during setup"
                );
                return Ok(());
            }
            loop {
                match self.event().await? {
                    Event::DamageNotify(e) if e.damage == self.damage => break,
                    Event::UnmapNotify(_) | Event::DestroyNotify(_) | Event::Error(_) => {
                        bail!("window unavailable during setup")
                    }
                    _ => {}
                }
            }
        }
    }

    async fn event(&self) -> Result<Event> {
        loop {
            // A synchronous X reply can have drained the socket into x11rb.
            if let Some(event) = self.fd.get_ref().0.conn.poll_for_event()? {
                return Ok(event);
            }
            let mut ready = self.fd.readable().await?;
            ready.clear_ready();
        }
    }

    pub async fn run(self, paint: watch::Sender<u64>) -> Result<()> {
        let x = &self.fd.get_ref().0;
        let mut deliveries = DELIVERIES.subscribe();
        let mut guard = None;
        loop {
            tokio::select! {
                biased;
                _ = paint.closed() => return Ok(()),
                delivery = deliveries.recv(), if self.restack != 0 => {
                    guard = delivery.ok().filter(|(pid,_,before)| {
                        *pid==self.pid && before.previous_owner.is_some_and(|owner|owner!=self.pid)
                            && before.active.is_some() && before.stacking_top==before.active
                            && before.clients.contains(&self.target)
                    });
                }
                event = self.event() => match event? {
                    Event::UnmapNotify(_) | Event::DestroyNotify(_) | Event::Error(_) => return Ok(()),
                    Event::ConfigureNotify(e) if e.window==self.target && (e.width,e.height)!=self.size => return Ok(()),
                    Event::PropertyNotify(e) if e.window==self.target && e.atom==x.atoms.net_wm_pid => return Ok(()),
                    Event::DamageNotify(e) if e.damage==self.damage => {
                        x.conn.damage_subtract(self.damage,x11rb::NONE,x11rb::NONE)?;
                        x.conn.flush()?;
                        paint.send_modify(|n| *n += 1);
                    }
                    Event::PropertyNotify(e) if e.window==x.root && e.atom==x.atoms.net_active_window => guard=None,
                    Event::PropertyNotify(e) if e.window==x.root && e.atom==x.atoms.net_client_list_stacking => {
                        if let Some((_, at, before)) = guard.as_ref() {
                            if at.elapsed()>Duration::from_secs(1) || self.restore_dialog(before)? {
                                guard=None;
                            }
                        }
                    }
                    _=>{}
                }
            }
        }
    }

    // Request one relative restack of a *new* transient. Never activate a
    // window, send input, or force an always-on-top/below flag. Abandon the
    // correction on any focus transfer or unrelated window above the user.
    fn restore_dialog(&self, before: &FocusSnapshot) -> Result<bool> {
        let x = &self.fd.get_ref().0;
        let Some(active) = before.active else {
            return Ok(true);
        };
        let stack = x.client_list();
        let Some(start) = stack.iter().position(|w| *w == active) else {
            return Ok(true);
        };
        let above = &stack[start + 1..];
        let Some(&dialog) = above.last() else {
            return Ok(false);
        };
        if before.clients.contains(&dialog)
            || x.transient_for(dialog) != Some(self.target)
            || x.window_pid(dialog) != Some(self.pid)
        {
            return Ok(false);
        }
        if (above != [dialog] && above != [self.target, dialog])
            || x.window_pid(self.target) != Some(self.pid)
            || x.window_pid(active) != before.previous_owner
            || x.core_focus().0 != before.core_focus
            || x.active_window() != Some(active)
        {
            return Ok(true);
        }
        let event = ClientMessageEvent::new(
            32,
            dialog,
            self.restack,
            [2, active, u32::from(StackMode::BELOW), 0, 0],
        );
        x.conn.send_event(
            false,
            x.root,
            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
            event,
        )?;
        x.conn.flush()?;
        Ok(true)
    }
}
