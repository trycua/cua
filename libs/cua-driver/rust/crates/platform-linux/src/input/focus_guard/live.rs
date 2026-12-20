// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! One X11 subscription for a live view. Damage wakes the ordinary authorized
//! capture path. This subscription never reads pixels or changes focus.

use super::X;
use anyhow::{bail, ensure, Context, Result};
use std::os::fd::{AsRawFd, RawFd};
use std::time::Duration;
use tokio::io::unix::AsyncFd;
use tokio::sync::watch;
use x11rb::connection::Connection;
use x11rb::protocol::composite::{ConnectionExt as _, Redirect};
use x11rb::protocol::damage::{ConnectionExt as _, ReportLevel};
use x11rb::protocol::xfixes::ConnectionExt as _;
use x11rb::protocol::xproto::{
    ChangeWindowAttributesAux, ConnectionExt as _, EventMask, Rectangle, Window,
};
use x11rb::protocol::Event;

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
}

impl WindowWatch {
    pub async fn open(pid: u32, window: u64) -> Result<Self> {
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
        let feed = Self {
            fd: AsyncFd::new(Socket(x))?,
            target,
            pid,
            damage,
            size: (geom.width, geom.height),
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
        loop {
            let event = tokio::select! {
                biased;
                _ = paint.closed() => return Ok(()),
                event = self.event() => event?,
            };
            match event {
                Event::UnmapNotify(_) | Event::DestroyNotify(_) | Event::Error(_) => return Ok(()),
                Event::ConfigureNotify(e)
                    if e.window == self.target && (e.width, e.height) != self.size =>
                {
                    return Ok(())
                }
                Event::PropertyNotify(e)
                    if e.window == self.target && e.atom == x.atoms.net_wm_pid =>
                {
                    return Ok(())
                }
                Event::DamageNotify(e) if e.damage == self.damage => {
                    x.conn
                        .damage_subtract(self.damage, x11rb::NONE, x11rb::NONE)?;
                    x.conn.flush()?;
                    paint.send_modify(|n| *n += 1);
                }
                _ => {}
            }
        }
    }
}
