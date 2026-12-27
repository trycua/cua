// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The X connection of one call, and proof (`_NET_WM_PING`) that the client
//! read what was sent to it.

use super::*;

pub(super) const PING_TIMEOUT: Duration = Duration::from_secs(1);

/// Open an X11 connection for background input injection, failing *loudly* and
/// actionably when input cannot be delivered — rather than letting a pure
/// Wayland session fall through to an X11 path that silently no-ops yet reports
/// success (#1921). On a pure Wayland session with the native backend off, this
/// returns a clear error naming the fix; otherwise it connects and, on any
/// connect failure, surfaces DISPLAY so the cause is diagnosable.
pub(super) fn connect_x11_for_input(req: Request<'_>) -> Result<(RustConnection, usize)> {
    if let Some(reason) = crate::wayland::wayland_input_unavailable_reason() {
        bail!("{reason}");
    }
    let (conn, screen) = RustConnection::connect(None).map_err(|e| {
        anyhow!(
            "cannot inject input: X11 connection failed (DISPLAY={:?}): {e}",
            std::env::var("DISPLAY").ok()
        )
    })?;
    req.fence(conn.stream())?;
    Ok((conn, screen))
}

/// Round-trip to the X server before the short-lived connection that sent
/// synthetic events is dropped. A bare flush is not enough: the server may
/// discard the tail of a client's request stream when the connection closes,
/// which drops the last key or button event (observed under Xvfb).
pub(super) fn settle_synthetic_events(conn: &RustConnection) {
    if let Ok(cookie) = conn.get_input_focus() {
        let _ = cookie.reply();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ClientSync {
    Confirmed,
    Unsupported,
    Unanswered,
}

pub(super) fn sync_client(conn: &RustConnection, window: Option<Window>) -> ClientSync {
    ping_client(conn, window, PING_TIMEOUT)
}

/// Wait until the client of `xid` has handled the input sent to it so far, for
/// at most `cap`.
///
/// A client that cannot prove it gets the whole `cap`: one that does not
/// answer `_NET_WM_PING`, and any window outside native X11, where a ping can
/// overtake input the compositor still holds.
pub(crate) fn settle_client(xid: u64, cap: Duration) {
    let until = Instant::now() + cap;
    let handled = crate::desktop::desktop() == crate::desktop::Desktop::X11
        && Window::try_from(xid).is_ok_and(|window| {
            RustConnection::connect(None)
                .is_ok_and(|(conn, _)| client_handled_input(&conn, window, until))
        });
    if !handled {
        sleep(until.saturating_duration_since(Instant::now()));
    }
}

/// Two answers prove the client read its events and finished a dispatch turn
/// (see [`required_pings`](crate::x11_focus_ready::required_pings)). No X event
/// reports that its input method followed the widget focus, so
/// [`POST_FOCUS_SETTLE`](crate::x11_focus_ready::POST_FOCUS_SETTLE) passes
/// before the third, which covers a uinput event the server read late.
pub(super) fn client_handled_input(conn: &RustConnection, window: Window, until: Instant) -> bool {
    let left = || until.saturating_duration_since(Instant::now());
    let answers = || ping_client(conn, Some(window), left()) == ClientSync::Confirmed;
    answers() && answers() && {
        sleep(crate::x11_focus_ready::POST_FOCUS_SETTLE.min(left()));
        answers()
    }
}

/// The next event on `conn`, or `None` at `until` or on a lost connection.
pub(super) fn event_before(
    conn: &RustConnection,
    until: Instant,
) -> Option<x11rb::protocol::Event> {
    use std::os::fd::AsRawFd;
    while Instant::now() < until {
        if let Some(event) = conn.poll_for_event().ok()? {
            return Some(event);
        }
        let mut socket = libc::pollfd {
            fd: conn.stream().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let ms = until.saturating_duration_since(Instant::now()).as_millis() as i32;
        // SAFETY: the connection outlives this single, initialized pollfd.
        if unsafe { libc::poll(&mut socket, 1, ms + 1) } <= 0 {
            return None;
        }
    }
    None
}

pub(super) fn ping_client(
    conn: &RustConnection,
    window: Option<Window>,
    timeout: Duration,
) -> ClientSync {
    let atom = |name: &str| {
        conn.intern_atom(false, name.as_bytes())
            .ok()?
            .reply()
            .ok()
            .map(|reply| reply.atom)
    };
    let (Some(window), Some(protocols), Some(ping)) =
        (window, atom("WM_PROTOCOLS"), atom("_NET_WM_PING"))
    else {
        return ClientSync::Unsupported;
    };
    let Some(window) = ping_window(conn, window, protocols, ping) else {
        return ClientSync::Unsupported;
    };
    let root = conn.setup().roots[0].root;
    let listen = ChangeWindowAttributesAux::new().event_mask(EventMask::SUBSTRUCTURE_NOTIFY);
    // The clock tells this ping's answer from a late one to an earlier ping.
    let serial = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(1, |now| now.as_nanos() as u32);
    let event = ClientMessageEvent::new(32, window, protocols, [ping, serial, window, 0, 0]);
    if conn.change_window_attributes(root, &listen).is_err()
        || conn
            .send_event(false, window, EventMask::NO_EVENT, event)
            .is_err()
        || conn.flush().is_err()
    {
        return ClientSync::Unanswered;
    }
    let deadline = Instant::now() + timeout;
    while let Some(event) = event_before(conn, deadline) {
        if matches!(event, x11rb::protocol::Event::ClientMessage(pong)
            if pong.type_ == protocols && pong.data.as_data32()[..3] == [ping, serial, window])
        {
            return ClientSync::Confirmed;
        }
    }
    ClientSync::Unanswered
}

pub(super) fn ping_window(
    conn: &RustConnection,
    focus: Window,
    protocols: Atom,
    ping: Atom,
) -> Option<Window> {
    if focus == x11rb::NONE || focus == u32::from(InputFocus::POINTER_ROOT) {
        return None;
    }
    let client = !conn.setup().resource_id_mask;
    let mut window = focus;
    while window != x11rb::NONE && window & client == focus & client {
        let protocols = conn
            .get_property(false, window, protocols, AtomEnum::ATOM, 0, 64)
            .ok()?
            .reply()
            .ok()?;
        if protocols
            .value32()
            .is_some_and(|mut atoms| atoms.any(|atom| atom == ping))
        {
            return Some(window);
        }
        window = conn.query_tree(window).ok()?.reply().ok()?.parent;
    }
    None
}
