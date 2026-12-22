// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Keep the XID namespace at the X11 boundary. An object number received
//! over Wayland (including an XWayland surface's compositor id) is never a
//! resource on this X connection.

use anyhow::{ensure, Result};
use x11rb::connection::Connection;
use x11rb::cookie::Cookie;
use x11rb::errors::ConnectionError;
use x11rb::protocol::xproto::{ConnectionExt, TranslateCoordinatesReply, Window};
use x11rb::rust_connection::RustConnection;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct XWindow(Window);

impl XWindow {
    /// Already in the server's namespace, e.g. from QueryTree or Setup.
    pub(crate) fn server(window: Window) -> Self {
        Self(window)
    }

    pub(crate) fn target(id: u64) -> Result<Self> {
        Self::checked(id, crate::session::backend())
    }

    fn checked(id: u64, backend: crate::session::Backend) -> Result<Self> {
        ensure!(
            backend != crate::session::Backend::Wayland,
            "window_identity_stale: a compositor id is not an X11 window"
        );
        ensure!(id != 0, "invalid X11 window id");
        Ok(Self(id.try_into()?))
    }

    pub(crate) fn translate(
        self,
        conn: &RustConnection,
        to: Self,
        x: i16,
        y: i16,
    ) -> std::result::Result<Cookie<'_, RustConnection, TranslateCoordinatesReply>, ConnectionError>
    {
        conn.translate_coordinates(self.0, to.0, x, y)
    }

    pub(crate) fn geometry(self) -> Result<(i32, i32, u32, u32)> {
        let (conn, screen) = RustConnection::connect(None)?;
        let root = Self::server(conn.setup().roots[screen].root);
        let geometry = conn.get_geometry(self.0)?;
        let origin = self.translate(&conn, root, 0, 0)?;
        let geometry = geometry.reply()?;
        let origin = origin.reply()?;
        ensure!(origin.same_screen, "X11 target is on a different screen");
        Ok((
            origin.dst_x.into(),
            origin.dst_y.into(),
            geometry.width.into(),
            geometry.height.into(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::Backend;
    #[test]
    fn ids_from_a_native_session_never_alias_x_resources() {
        for id in [0, 1, u64::from(u32::MAX), u64::MAX] {
            assert!(XWindow::checked(id, Backend::Wayland).is_err());
        }
        assert!(XWindow::checked(1 << 32 | 7, Backend::X11).is_err());
        assert!(XWindow::checked(0, Backend::X11).is_err());
        assert_eq!(
            XWindow::checked(7, Backend::XWayland).unwrap(),
            XWindow::server(7)
        );
    }
}
