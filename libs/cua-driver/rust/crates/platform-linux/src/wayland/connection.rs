// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! One Wayland client connection: the registry state every wlroots operation
//! shares, bounded round trips, and the globals the health report probes.

use super::compositor::{owner, WaylandCompositor};
use super::logical_layout::{track_outputs, Outputs};
use super::primary_seat;
use crate::wlr_foreign_toplevel::LiveToplevel;
use std::collections::HashMap;
use std::path::Path;
use std::time::{Duration, Instant};
use wayland_client::protocol::wl_buffer::WlBuffer;
use wayland_client::protocol::wl_callback::WlCallback;
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::protocol::wl_seat::WlSeat;
use wayland_client::protocol::wl_shm::WlShm;
use wayland_client::protocol::wl_shm_pool::WlShmPool;
use wayland_client::protocol::{wl_output, wl_shm};
use wayland_client::{
    event_created_child, Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum,
};
use wayland_protocols_wlr::foreign_toplevel::v1::client::zwlr_foreign_toplevel_handle_v1::{
    self as ftl_handle, ZwlrForeignToplevelHandleV1,
};
use wayland_protocols_wlr::foreign_toplevel::v1::client::zwlr_foreign_toplevel_manager_v1::{
    self as ftl_manager, ZwlrForeignToplevelManagerV1, EVT_TOPLEVEL_OPCODE,
};
use wayland_protocols_wlr::screencopy::v1::client::zwlr_screencopy_frame_v1::{
    self as scrcopy_frame, ZwlrScreencopyFrameV1,
};
use wayland_protocols_wlr::screencopy::v1::client::zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1;
use wayland_protocols_wlr::virtual_pointer::v1::client::zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1;
use wayland_protocols_wlr::virtual_pointer::v1::client::zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1;

/// Per-capture in-flight state populated by the screencopy frame Dispatch.
#[derive(Default)]
pub(super) struct CaptureState {
    pub(super) buffer: Option<(wl_shm::Format, u32, u32, u32)>,
    pub(super) y_invert: bool,
    pub(super) ready: bool,
    pub(super) failed: bool,
}

#[derive(Default)]
pub(super) struct State {
    pub(super) manager: Option<ZwlrForeignToplevelManagerV1>,
    pub(super) toplevels: HashMap<u32, LiveToplevel>,
    // Live handles + a seat, kept so `click` can `activate` a target toplevel by
    // its window_id (foreign-toplevel protocol id) — the focus-based input model.
    pub(super) handles: HashMap<u32, ZwlrForeignToplevelHandleV1>,
    pub(super) seats: primary_seat::Seats<WlSeat>,
    // Virtual-pointer manager + output dimensions, so `click` can land a real
    // button press at the output centre (over the just-activated window).
    pub(super) vptr_manager: Option<ZwlrVirtualPointerManagerV1>,
    pub(super) outputs: Outputs,
    // Native screencopy capture state.
    pub(super) scrcopy_manager: Option<ZwlrScreencopyManagerV1>,
    pub(super) shm: Option<WlShm>,
    pub(super) capture: CaptureState,
    // Advertised staging capture globals. The health report only needs their
    // presence, so they are not bound.
    ext_image_copy_capture: bool,
    ext_output_image_capture_source: bool,
}

client_state!(State, seats);
track_outputs!(State, outputs);

// ── One client: its globals, state and round trips ───────────────────────────

/// One global the compositor advertised, for a client's state to bind.
pub(super) struct Global<'a, S: 'static> {
    registry: &'a WlRegistry,
    pub(super) name: u32,
    pub(super) interface: &'a str,
    version: u32,
    pub(super) qh: &'a QueueHandle<S>,
}

impl<S: 'static> Global<'_, S> {
    /// Bind this global when it is an `I`, at `max` or the advertised version.
    pub(super) fn bind<I: Proxy + 'static>(&self, max: u32) -> Option<I>
    where
        S: Dispatch<I, ()>,
    {
        self.bind_with(max, ())
    }

    /// [`Global::bind`] with `data` for the object's events.
    pub(super) fn bind_with<I, U>(&self, max: u32, data: U) -> Option<I>
    where
        I: Proxy + 'static,
        U: Send + Sync + 'static,
        S: Dispatch<I, U>,
    {
        (self.interface == I::interface().name).then(|| {
            self.registry
                .bind(self.name, self.version.min(max), self.qh, data)
        })
    }

    /// Keep this global in `slot` when it is an `I`.
    pub(super) fn bind_to<I: Proxy + 'static>(&self, slot: &mut Option<I>, max: u32)
    where
        S: Dispatch<I, ()>,
    {
        if let Some(object) = self.bind(max) {
            *slot = Some(object);
        }
    }

    pub(super) fn version(&self) -> u32 {
        self.version
    }
}

/// A client's state, told of each global as the compositor announces it.
pub(super) trait Globals: Sized + 'static {
    fn global(&mut self, global: Global<'_, Self>);
    fn removed(&mut self, _name: u32) {}
}

/// Hands registry events to [`Globals`]; [`client_state`] delegates to it.
pub(super) struct Registry;

impl<S: Globals + Dispatch<WlRegistry, ()>> Dispatch<WlRegistry, (), S> for Registry {
    fn event(
        state: &mut S,
        registry: &WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<S>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => state.global(Global {
                registry,
                name,
                interface: &interface,
                version,
                qh,
            }),
            wl_registry::Event::GlobalRemove { name } => state.removed(name),
            _ => {}
        }
    }
}

/// Make a [`Globals`] type the state of a [`Client`]. Named with its `seats`
/// field, it also collects the seats' names.
macro_rules! client_state {
    ($state:ty) => {
        wayland_client::delegate_dispatch!($state: [
            wayland_client::protocol::wl_registry::WlRegistry: ()
        ] => $crate::wayland::connection::Registry);
        wayland_client::delegate_dispatch!($state: [
            wayland_client::protocol::wl_callback::WlCallback: $crate::wayland::connection::Answered
        ] => $crate::wayland::connection::Answered);
    };
    ($state:ty, $seats:ident) => {
        $crate::wayland::connection::client_state!($state);
        impl wayland_client::Dispatch<wayland_client::protocol::wl_seat::WlSeat, ()> for $state {
            fn event(
                state: &mut Self,
                seat: &wayland_client::protocol::wl_seat::WlSeat,
                event: wayland_client::protocol::wl_seat::Event,
                _: &(),
                _: &wayland_client::Connection,
                _: &wayland_client::QueueHandle<Self>,
            ) {
                if let wayland_client::protocol::wl_seat::Event::Name { name } = event {
                    state.$seats.name(seat, name);
                }
            }
        }
    };
}
pub(super) use client_state;

/// Objects whose events a client's state has no use for.
macro_rules! ignore_events {
    ($state:ty: $($interface:ty),+ $(,)?) => {
        $(wayland_client::delegate_noop!($state: ignore $interface);)+
    };
}
pub(super) use ignore_events;

/// A Wayland client: its connection, event queue and state.
pub(super) struct Client<S: 'static> {
    pub(super) connection: Connection,
    pub(super) queue: EventQueue<S>,
    pub(super) state: S,
}

impl<S> Client<S>
where
    S: Dispatch<WlRegistry, ()> + Dispatch<WlCallback, Answered> + 'static,
{
    /// `state` once the compositor has announced its globals.
    pub(super) fn open(
        connection: Connection,
        state: S,
        deadline: Option<Instant>,
    ) -> anyhow::Result<Self> {
        let mut client = Self::new(connection, state);
        client.roundtrip(deadline)?;
        Ok(client)
    }

    /// A client whose registry is requested but not yet read.
    pub(super) fn new(connection: Connection, state: S) -> Self {
        let queue = connection.new_event_queue();
        connection.display().get_registry(&queue.handle(), ());
        Self {
            connection,
            queue,
            state,
        }
    }

    pub(super) fn qh(&self) -> QueueHandle<S> {
        self.queue.handle()
    }

    /// Wait until the compositor has answered every request sent so far.
    ///
    /// A `deadline` bounds the wait, by [`ATTESTED_ROUNDTRIP_TIMEOUT`] at most;
    /// attested connections pass one. `EventQueue::roundtrip`, used without,
    /// blocks until the compositor answers, so a stalled one would hang the
    /// call and leave a pressed button held.
    pub(super) fn roundtrip(&mut self, deadline: Option<Instant>) -> anyhow::Result<()> {
        let Some(deadline) = deadline else {
            self.queue.roundtrip(&mut self.state)?;
            return Ok(());
        };
        let deadline = deadline.min(Instant::now() + ATTESTED_ROUNDTRIP_TIMEOUT);
        let answered = self.sync();
        if !poll_until(&mut self.queue, &mut self.state, deadline, |_| {
            answered.is_set()
        })? {
            return Err(RoundTripTimedOut.into());
        }
        Ok(())
    }

    /// `count` round trips: an object bound in one sends its state in the next.
    pub(super) fn roundtrips(
        &mut self,
        count: u32,
        deadline: Option<Instant>,
    ) -> anyhow::Result<()> {
        (0..count).try_for_each(|_| self.roundtrip(deadline))
    }

    /// Dispatch events until `done(state)`, or fail naming `what` at `deadline`.
    pub(super) fn dispatch_until(
        &mut self,
        what: &str,
        deadline: Instant,
        done: impl Fn(&S) -> bool,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            poll_until(&mut self.queue, &mut self.state, deadline, done)?,
            "wayland capture timed out waiting for {what}"
        );
        Ok(())
    }

    /// [`Client::dispatch_until`], counting only what the compositor reports
    /// once it has read every request sent so far.
    pub(super) fn sync_until(
        &mut self,
        what: &str,
        deadline: Instant,
        done: impl Fn(&S) -> bool,
    ) -> anyhow::Result<()> {
        let answered = self.sync();
        self.dispatch_until(what, deadline, |state| answered.is_set() && done(state))
    }

    fn sync(&self) -> Answered {
        let answered = Answered::default();
        self.connection.display().sync(&self.qh(), answered.clone());
        answered
    }
}

// ── Bounded waits on an attested connection ──────────────────────────────────

/// How long one round trip with an attested compositor may take.
const ATTESTED_ROUNDTRIP_TIMEOUT: Duration = Duration::from_secs(1);

/// An attested pointer action's deadline when its worker serves no tool call
/// with one (see [`crate::input::action`]).
pub(super) const ATTESTED_POINTER_TIMEOUT: Duration = Duration::from_secs(12);

/// The connection may still be usable after a timeout.
#[derive(Debug)]
pub(super) struct RoundTripTimedOut;

impl std::fmt::Display for RoundTripTimedOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("niri did not answer a Wayland round trip in time")
    }
}

impl std::error::Error for RoundTripTimedOut {}

#[derive(Debug)]
pub(crate) enum DisplayLivenessError {
    Unavailable,
    Stalled(String),
}

struct NoopState;
wayland_client::delegate_dispatch!(NoopState: [WlCallback: Answered] => Answered);

/// Bound the initial handshake without requiring a particular clipboard protocol.
pub(crate) fn probe_display_liveness(
    socket: &Path,
    timeout: Duration,
) -> Result<(), DisplayLivenessError> {
    use libc::{EACCES, ECONNREFUSED, EISDIR, ENAMETOOLONG, ENOENT, ENOTDIR, ENOTSOCK};
    use std::io::ErrorKind::*;
    use DisplayLivenessError::{Stalled, Unavailable};
    let deadline = Instant::now() + timeout;
    let stream =
        super::connect_unix(socket, timeout).map_err(|e| match (e.kind(), e.raw_os_error()) {
            (NotFound | ConnectionRefused | PermissionDenied | InvalidInput | NotADirectory, _)
            | (
                _,
                Some(ENOENT | ECONNREFUSED | EACCES | ENOTDIR | EISDIR | ENOTSOCK | ENAMETOOLONG),
            ) => Unavailable,
            _ => Stalled(format!("Wayland clipboard probe could not connect: {e}")),
        })?;
    let conn = Connection::from_socket(stream)
        .map_err(|e| Stalled(format!("Wayland clipboard probe failed: {e}")))?;
    let mut queue = conn.new_event_queue();
    let answered = Answered::default();
    conn.display().sync(&queue.handle(), answered.clone());
    match poll_until(&mut queue, &mut NoopState, deadline, |_| answered.is_set()) {
        Ok(true) => Ok(()),
        Ok(false) => Err(Stalled("Wayland clipboard probe timed out".into())),
        Err(e) => Err(Stalled(format!("Wayland clipboard probe failed: {e:#}"))),
    }
}

/// Set when the `wl_display.sync` it was sent with is answered.
#[derive(Clone, Default)]
pub(super) struct Answered(std::sync::Arc<std::sync::atomic::AtomicBool>);

impl Answered {
    fn is_set(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::Acquire)
    }
}

impl<D: Dispatch<WlCallback, Answered>> Dispatch<WlCallback, Answered, D> for Answered {
    fn event(
        _: &mut D,
        _: &WlCallback,
        _: wayland_client::protocol::wl_callback::Event,
        answered: &Answered,
        _: &Connection,
        _: &QueueHandle<D>,
    ) {
        answered.0.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Dispatch events until `done(state)`, or answer `false` at `deadline`.
/// Equivalent to `blocking_dispatch` but with a hard timeout, so a compositor
/// that never answers (or a damage-gated copy) cannot wedge the caller.
fn poll_until<S: 'static>(
    queue: &mut wayland_client::EventQueue<S>,
    state: &mut S,
    deadline: Instant,
    done: impl Fn(&S) -> bool,
) -> anyhow::Result<bool> {
    use anyhow::Context as _;
    use std::os::fd::AsRawFd as _;
    loop {
        queue
            .dispatch_pending(state)
            .context("wayland dispatch failed")?;
        if done(state) {
            return Ok(true);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(false);
        }
        queue.flush().context("wayland flush failed")?;
        let Some(guard) = queue.prepare_read() else {
            continue; // events already queued — dispatch them
        };
        let fd = guard.connection_fd().as_raw_fd();
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let timeout_ms = remaining.as_millis().clamp(1, i32::MAX as u128) as i32;
        let n = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if n < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err).context("poll on wayland fd failed");
        }
        if n == 0 {
            continue;
        }
        match guard.read() {
            Ok(_) => {}
            // Another reader (none in practice — one connection per capture)
            // or a spurious wakeup; loop and retry.
            Err(wayland_client::backend::WaylandError::Io(e))
                if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(e) => return Err(e).context("wayland read failed"),
        }
    }
}

/// The session's compositor when it attests its connections.
pub(super) fn attested() -> Option<&'static dyn WaylandCompositor> {
    owner().filter(|owner| owner.attests_connections().is_some())
}

/// The Wayland connection for capture or pointer input: a socket connected
/// within a deadline and proven to reach the recognised compositor when it is
/// `attested`.
pub(super) fn wayland_connection(
    attested: Option<&'static dyn WaylandCompositor>,
) -> anyhow::Result<Connection> {
    match attested {
        Some(compositor) => compositor.connect(),
        None => Ok(Connection::connect_to_env()?),
    }
}

impl Globals for State {
    fn global(&mut self, global: Global<'_, Self>) {
        global.bind_to(&mut self.manager, 3);
        global.bind_to(&mut self.vptr_manager, 2);
        global.bind_to(&mut self.scrcopy_manager, 3);
        global.bind_to(&mut self.shm, 1);
        if let Some(seat) = global.bind(7) {
            self.seats.add(seat);
        }
        self.outputs.global(&global);
        self.ext_image_copy_capture |= global.interface == "ext_image_copy_capture_manager_v1";
        self.ext_output_image_capture_source |=
            global.interface == "ext_output_image_capture_source_manager_v1";
    }
    fn removed(&mut self, name: u32) {
        self.outputs.removed(name);
    }
}

/// Whether a `wl_output.mode` event carries the protocol's `current` flag.
/// Compositors such as Mir emit every connector mode in order with only the
/// active mode flagged `current`, so accepting unflagged trailing modes would
/// overwrite the active output dimensions with a smaller resolution.
pub(super) fn is_current_output_mode(flags: WEnum<wl_output::Mode>) -> bool {
    match flags {
        WEnum::Value(mode) => mode.contains(wl_output::Mode::Current),
        WEnum::Unknown(bits) => bits & wl_output::Mode::Current.bits() != 0,
    }
}

ignore_events!(State: ZwlrVirtualPointerManagerV1, ZwlrVirtualPointerV1, WlShm, WlShmPool,
    WlBuffer, ZwlrScreencopyManagerV1);

impl Dispatch<ZwlrScreencopyFrameV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ZwlrScreencopyFrameV1,
        event: scrcopy_frame::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            scrcopy_frame::Event::Buffer {
                format,
                width,
                height,
                stride,
            } => {
                if let WEnum::Value(format) = format {
                    state.capture.buffer = Some((format, width, height, stride));
                } else {
                    state.capture.failed = true;
                }
            }
            scrcopy_frame::Event::Flags {
                flags: WEnum::Value(f),
            } => {
                state.capture.y_invert = f.contains(scrcopy_frame::Flags::YInvert);
            }
            scrcopy_frame::Event::Ready { .. } => {
                state.capture.ready = true;
            }
            scrcopy_frame::Event::Failed => {
                state.capture.failed = true;
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwlrForeignToplevelManagerV1, ()> for State {
    fn event(
        _state: &mut Self,
        _: &ZwlrForeignToplevelManagerV1,
        _event: ftl_manager::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // The `toplevel` event creates a handle object (see event_created_child!);
        // the handle's own events carry the title/app_id we collect below.
    }

    event_created_child!(State, ZwlrForeignToplevelManagerV1, [
        EVT_TOPLEVEL_OPCODE => (ZwlrForeignToplevelHandleV1, ()),
    ]);
}

impl Dispatch<ZwlrForeignToplevelHandleV1, ()> for State {
    fn event(
        state: &mut Self,
        handle: &ZwlrForeignToplevelHandleV1,
        event: ftl_handle::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let id = handle.id().protocol_id();
        state.handles.entry(id).or_insert_with(|| handle.clone());
        let tl = state.toplevels.entry(id).or_default();
        tl.protocol_id = id;
        match event {
            ftl_handle::Event::Title { title } => tl.title = title,
            ftl_handle::Event::AppId { app_id } => tl.app_id = app_id,
            ftl_handle::Event::State { state } => {
                tl.activated = foreign_toplevel_state_is_activated(&state)
            }
            ftl_handle::Event::Closed => tl.closed = true,
            _ => {}
        }
    }
}

fn foreign_toplevel_state_is_activated(state: &[u8]) -> bool {
    state
        .chunks_exact(std::mem::size_of::<u32>())
        .any(|bytes| u32::from_ne_bytes(bytes.try_into().expect("four-byte state")) == 2)
}

#[derive(Debug, thiserror::Error)]
#[error("compositor does not expose {0}")]
pub(super) struct ProtocolUnsupported(&'static str);

/// The bound `global`, or [`ProtocolUnsupported`].
pub(super) fn exposed<I: Proxy>(global: &Option<I>) -> Result<I, ProtocolUnsupported> {
    global
        .clone()
        .ok_or(ProtocolUnsupported(I::interface().name))
}

/// Snapshot of which wlroots manager globals the running compositor advertises.
/// Used by the `health_report` Wayland backend probe to distinguish a working
/// session from one missing screencopy or virtual-pointer support.
#[derive(Default, Clone, Debug)]
pub struct WaylandManagers {
    pub foreign_toplevel: bool,
    pub screencopy: bool,
    pub virtual_pointer: bool,
    pub wl_shm: bool,
    /// Staging `ext-image-copy-capture-v1` manager — sway 1.10+, labwc
    /// 0.8+, KDE 6.2+, GNOME mutter 47+.
    pub ext_image_copy_capture: bool,
    /// Companion `ext-output-image-capture-source-v1` source manager —
    /// required to capture a `wl_output` via the staging protocol.
    pub ext_output_image_capture_source: bool,
}

/// Perform a single registry roundtrip and report which of the manager
/// interfaces the doctor cares about advertise themselves. Returns `Err` only
/// when we can't even open a Wayland connection — a successful connect with
/// no managers still resolves to an all-false snapshot.
pub fn probe_managers() -> anyhow::Result<WaylandManagers> {
    let state = Client::open(Connection::connect_to_env()?, State::default(), None)?.state;
    Ok(WaylandManagers {
        foreign_toplevel: state.manager.is_some(),
        screencopy: state.scrcopy_manager.is_some(),
        virtual_pointer: state.vptr_manager.is_some(),
        wl_shm: state.shm.is_some(),
        ext_image_copy_capture: state.ext_image_copy_capture,
        ext_output_image_capture_source: state.ext_output_image_capture_source,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::{UnixListener, UnixStream};

    #[test]
    fn unusable_displays_allow_clipboard_fallback() {
        use std::fs;
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wayland-0");
        let unavailable = |path: &Path| {
            let probe = probe_display_liveness(path, Duration::from_millis(100));
            assert!(
                matches!(probe, Err(DisplayLivenessError::Unavailable)),
                "{path:?}: {probe:?}"
            );
        };
        unavailable(&path);
        unavailable(&dir.path().join("w".repeat(120)));
        let file = dir.path().join("file");
        fs::write(&file, "").unwrap();
        unavailable(&file.join("wayland-0"));
        let listener = UnixListener::bind(&path).unwrap();
        if crate::proc_fs::effective_uid() != 0 {
            fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
            unavailable(&path);
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        }
        drop(listener);
        unavailable(&path);
    }

    #[test]
    fn full_display_backlog_is_a_bounded_clipboard_error() {
        use socket2::{Domain, SockAddr, Socket, Type};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wayland-0");
        let listener = Socket::new(Domain::UNIX, Type::STREAM, None).unwrap();
        listener.bind(&SockAddr::unix(&path).unwrap()).unwrap();
        listener.listen(0).unwrap();
        let _queued = UnixStream::connect(&path).unwrap();
        let started = Instant::now();
        let result = probe_display_liveness(&path, Duration::from_millis(100));
        assert!(matches!(result, Err(DisplayLivenessError::Stalled(_))));
        assert!(started.elapsed() < Duration::from_millis(800));
    }

    #[test]
    fn a_niri_that_stops_answering_ends_the_round_trip_at_its_deadline() {
        // A compositor end that reads nothing and answers nothing.
        let (client, _server) = std::os::unix::net::UnixStream::pair().unwrap();
        let connection = wayland_client::Connection::from_socket(client).unwrap();
        let started = Instant::now();
        let deadline = started + Duration::from_millis(200);
        let stalled = Client::open(connection, State::default(), Some(deadline))
            .err()
            .unwrap();
        assert_eq!(
            stalled.to_string(),
            "niri did not answer a Wayland round trip in time"
        );
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn foreign_toplevel_state_requires_activated_value() {
        let states = [0_u32, 2_u32, 3_u32]
            .into_iter()
            .flat_map(u32::to_ne_bytes)
            .collect::<Vec<_>>();
        assert!(foreign_toplevel_state_is_activated(&states));

        let inactive = [0_u32, 1_u32, 3_u32]
            .into_iter()
            .flat_map(u32::to_ne_bytes)
            .collect::<Vec<_>>();
        assert!(!foreign_toplevel_state_is_activated(&inactive));
    }

    #[test]
    fn foreign_toplevel_state_ignores_incomplete_wire_values() {
        assert!(!foreign_toplevel_state_is_activated(&[2, 0, 0]));
    }
}
