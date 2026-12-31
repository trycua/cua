// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Raise a listed COSMIC window via `zcosmic_toplevel_manager_v1`.
//!
//! A committed activated state suffices for an explicit raise. An exclusive
//! layer surface can still own the keyboard, so this adapter never authorises
//! global input or tries to restore focus.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use cua_driver_core::desktop_state::foreground;
use wayland_client::protocol::wl_seat::WlSeat;
use wayland_client::{event_created_child, Connection, Dispatch, Proxy, QueueHandle};

use wayland_protocols::ext::foreign_toplevel_list::v1::client::{
    ext_foreign_toplevel_handle_v1::{self as ext_handle, ExtForeignToplevelHandleV1},
    ext_foreign_toplevel_list_v1::{
        self as ext_list, ExtForeignToplevelListV1, EVT_TOPLEVEL_OPCODE,
    },
};

use super::compositor::{WaylandCompositor, FOCUS_CONFIRM_CAP};
use super::compositor_peer::{declares_desktop, wayland_connection_with_timeout};
use super::connection::{client_state, Client, DeferredGlobal, Global, Globals, RoundTripTimedOut};
use super::ext_toplevel;
use super::{is_inject_mode, is_wayland};
use crate::routes::Outcome;
use crate::wlr_foreign_toplevel::verify_pid_ownership;

use self::protocol::info::{
    zcosmic_toplevel_handle_v1::{self as cosmic_handle, ZcosmicToplevelHandleV1},
    zcosmic_toplevel_info_v1::{self as cosmic_info, ZcosmicToplevelInfoV1},
};
use self::protocol::management::zcosmic_toplevel_manager_v1::{
    self as cosmic_manager, ZcosmicToplevelManagerV1,
};

// XML from pop-os/cosmic-protocols at 7410f60f26c711ee4b69e42453cb913fbfeb1922.
mod protocol {
    use wayland_protocols::ext::foreign_toplevel_list::v1::client as ext_list;
    use wayland_protocols::ext::workspace::v1::client as ext_workspace;

    macro_rules! client_protocol {
        ($name:ident, $xml:literal, [$($dependency:ident),*]) => {
            pub(super) mod $name {
                use wayland_client;
                use wayland_client::protocol::*;
                $(use super::$dependency::*;)*

                pub(super) mod __interfaces {
                    use wayland_client::protocol::__interfaces::*;
                    $(use super::super::$dependency::__interfaces::*;)*
                    wayland_scanner::generate_interfaces!($xml);
                }
                use self::__interfaces::*;
                wayland_scanner::generate_client_code!($xml);
            }
        };
    }

    client_protocol!(workspace, "protocol/cosmic-workspace-unstable-v1.xml", []);
    client_protocol!(
        info,
        "protocol/cosmic-toplevel-info-unstable-v1.xml",
        [ext_list, ext_workspace, workspace]
    );
    client_protocol!(
        management,
        "protocol/cosmic-toplevel-management-unstable-v1.xml",
        [ext_workspace, workspace, info]
    );
}

const STATE_ACTIVATED: u32 = cosmic_handle::State::Activated as u32;
const CAPABILITY_ACTIVATE: u32 =
    cosmic_manager::ZcosmicToplelevelManagementCapabilitiesV1::Activate as u32;

fn is_cosmic() -> bool {
    is_wayland() && !is_inject_mode() && declares_desktop("COSMIC")
}

struct Target {
    ext_pid: u32,
    proxy: ZcosmicToplevelHandleV1,
    pending_state: Option<bool>,
    committed_state: Option<bool>,
}

#[derive(Default)]
struct State {
    seats: super::primary_seat::Seats<WlSeat>,
    info: Option<ZcosmicToplevelInfoV1>,
    manager: Option<ZcosmicToplevelManagerV1>,
    activate_allowed: bool,
    ext_list_global: Option<DeferredGlobal>,
    ext_list: Option<ExtForeignToplevelListV1>,
    // Only the initial batch carries the stable identifier.
    pending_ext: HashMap<u32, Option<String>>,
    ext_handles: HashMap<u32, (String, ExtForeignToplevelHandleV1)>,
    target: Option<Target>,
}

impl Globals for State {
    fn global(&mut self, global: Global<'_, Self>) {
        // Binding the list would enumerate every window even on a denied session.
        global.defer_to::<ExtForeignToplevelListV1>(&mut self.ext_list_global, 1);
        // Version 1 creates its own handles instead of extending the ext list.
        if global.version() >= 2 {
            global.bind_to(&mut self.info, 2);
        }
        global.bind_to(&mut self.manager, 1);
        if let Some(seat) = global.bind(7) {
            self.seats.add(seat);
        }
    }

    fn removed(&mut self, name: u32) {
        if self
            .ext_list_global
            .as_ref()
            .is_some_and(|g| g.name() == name)
        {
            self.ext_list_global = None;
        }
    }
}

client_state!(State, seats);

impl Dispatch<ExtForeignToplevelListV1, ()> for State {
    fn event(
        state: &mut Self,
        list: &ExtForeignToplevelListV1,
        event: ext_list::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_list::Event::Toplevel { toplevel } => {
                let id = toplevel.id().protocol_id();
                state.ext_handles.remove(&id);
                state.pending_ext.insert(id, None);
            }
            ext_list::Event::Finished => {
                state.ext_list = None;
                list.destroy();
            }
            _ => {}
        }
    }

    event_created_child!(State, ExtForeignToplevelListV1, [
        EVT_TOPLEVEL_OPCODE => (ExtForeignToplevelHandleV1, ())
    ]);
}

impl Dispatch<ExtForeignToplevelHandleV1, ()> for State {
    fn event(
        state: &mut Self,
        handle: &ExtForeignToplevelHandleV1,
        event: ext_handle::Event,
        _: &(),
        connection: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let id = handle.id().protocol_id();
        match event {
            ext_handle::Event::Identifier { identifier } => {
                state.pending_ext.insert(id, Some(identifier));
            }
            ext_handle::Event::Done => {
                if let Some(Some(identifier)) = state.pending_ext.remove(&id) {
                    state.ext_handles.insert(id, (identifier, handle.clone()));
                }
            }
            ext_handle::Event::Closed => {
                state.pending_ext.remove(&id);
                state.ext_handles.remove(&id);
                let target = state.target.take_if(|target| target.ext_pid == id);
                if let Some(target) = &target {
                    target.proxy.destroy();
                }
                handle.destroy();
                if target.is_some() {
                    // A closed target ends confirmation without another sync.
                    let _ = connection.flush();
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<ZcosmicToplevelHandleV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ZcosmicToplevelHandleV1,
        event: cosmic_handle::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let (cosmic_handle::Event::State { state: raw }, Some(target)) =
            (event, &mut state.target)
        {
            target.pending_state = Some(words(&raw).any(|value| value == STATE_ACTIVATED));
        }
    }
}

impl Dispatch<ZcosmicToplevelInfoV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ZcosmicToplevelInfoV1,
        event: cosmic_info::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let (cosmic_info::Event::Done, Some(target)) = (event, &mut state.target) {
            target.committed_state = target.pending_state.take().or(target.committed_state);
        }
    }
}

impl Dispatch<ZcosmicToplevelManagerV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ZcosmicToplevelManagerV1,
        event: cosmic_manager::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let cosmic_manager::Event::Capabilities { capabilities } = event;
        state.activate_allowed = words(&capabilities).any(|value| value == CAPABILITY_ACTIVATE);
    }
}

fn words(raw: &[u8]) -> impl Iterator<Item = u32> + '_ {
    raw.chunks_exact(4)
        .map(|bytes| u32::from_ne_bytes(bytes.try_into().expect("four-byte word")))
}

impl State {
    fn has_globals(&self) -> bool {
        self.ext_list_global.is_some()
            && self.info.is_some()
            && self.manager.is_some()
            && self.seats.selected().is_some()
    }

    fn ext_pid_for_identifier(&self, identifier: &str) -> Option<u32> {
        let mut matches = self
            .ext_handles
            .iter()
            .filter_map(|(&id, (name, _))| (name == identifier).then_some(id));
        let id = matches.next()?;
        let pending_duplicate = self
            .pending_ext
            .values()
            .any(|name| name.as_deref() == Some(identifier));
        (matches.next().is_none() && !pending_duplicate).then_some(id)
    }
}

fn wayland_error(error: anyhow::Error, outcome: &str) -> anyhow::Error {
    if error.is::<RoundTripTimedOut>() {
        anyhow!(
            "foreground_unavailable: COSMIC did not answer a Wayland round trip in time; {outcome}"
        )
    } else {
        anyhow!("foreground_unavailable: {error:#}; {outcome}")
    }
}

/// COSMIC can defer info.done until a quiet refresh. Syncs keep even an idle
/// compositor advancing. Once it has answered, avoid starting a final sync
/// with less than one poll interval left to distinguish a missing commit
/// from an unresponsive display.
fn confirm_state(
    client: &mut Client<State>,
    deadline: Instant,
    mut ready: impl FnMut(&State) -> Result<bool>,
) -> Result<bool> {
    let mut answered = false;
    foreground::confirm(deadline, |limit| {
        if answered && limit.saturating_duration_since(Instant::now()) < foreground::POLL {
            return Ok(false);
        }
        client.roundtrip(Some(limit)).map_err(|error| {
            wayland_error(error, "activation was requested but could not be confirmed")
        })?;
        answered = true;
        ready(&client.state)
    })
}

fn raise(
    id: u64,
    pid: Option<u32>,
    connect: impl FnOnce(Duration) -> Result<Connection>,
) -> Result<bool> {
    let Some(identifier) = ext_toplevel::identifier_for(id) else {
        return Ok(false);
    };
    let deadline = foreground::operation_deadline(FOCUS_CONFIRM_CAP);
    let before_activation = |error| wayland_error(error, "no window was activated");
    let connection = connect(deadline.saturating_duration_since(Instant::now()))
        .context("could not connect to the Wayland display to raise a COSMIC window")
        .map_err(before_activation)?;
    let mut client =
        Client::open(connection, State::default(), Some(deadline)).map_err(before_activation)?;
    if !client.state.has_globals() {
        return Ok(false);
    }
    client
        .roundtrip(Some(deadline))
        .map_err(before_activation)?;
    if !client.state.has_globals() || !client.state.activate_allowed {
        return Ok(false);
    }

    let pid = pid.unwrap_or(0);
    verify_pid_ownership(pid, id, super::identity::listed_pid_ownership(pid, id))?;

    let qh = client.qh();
    let list = client
        .state
        .ext_list_global
        .take()
        .expect("registry checked before PID verification");
    client.state.ext_list = Some(list.bind(&qh));
    let mut ext_pid = None;
    for _ in 0..2 {
        client
            .roundtrip(Some(deadline))
            .map_err(before_activation)?;
        let state = &client.state;
        if state.ext_list.is_none() || !state.activate_allowed || state.seats.selected().is_none() {
            return Ok(false);
        }
        ext_pid = state.ext_pid_for_identifier(&identifier);
        if ext_pid.is_some() && state.pending_ext.is_empty() {
            break;
        }
    }
    let ext_pid = ext_pid.ok_or_else(|| {
        anyhow!(
            "foreground_unavailable: COSMIC no longer lists window {id} for pid {pid}; \
             no window was activated"
        )
    })?;

    let state = &mut client.state;
    let (Some(info), Some(manager), Some(seat)) =
        (&state.info, &state.manager, state.seats.selected())
    else {
        return Ok(false);
    };
    // Send both requests in the same flush, without waiting for a baseline refresh.
    let (_, ext_handle) = &state.ext_handles[&ext_pid];
    let proxy = info.get_cosmic_toplevel(ext_handle, &qh, ());
    if Instant::now() >= deadline {
        bail!(
            "foreground_unavailable: deadline expired before activating COSMIC window {id} \
             for pid {pid}; no window was activated"
        );
    }
    manager.activate(&proxy, &seat);
    state.target = Some(Target {
        ext_pid,
        proxy,
        pending_state: None,
        committed_state: None,
    });
    let confirmed = confirm_state(&mut client, deadline, |state| {
        let Some(target) = &state.target else {
            bail!(
                "foreground_unavailable: COSMIC window {id} for pid {pid} closed before \
                 activation was confirmed"
            );
        };
        if !state.activate_allowed {
            bail!(
                "foreground_unavailable: COSMIC's toplevel manager no longer advertises \
                 the activate capability for COSMIC window {id} for pid {pid}"
            );
        }
        Ok(target.committed_state == Some(true) && target.pending_state.is_none())
    })?;
    if !confirmed {
        bail!(
            "foreground_unavailable: COSMIC activation was requested for window {id} \
             (pid {pid}), but not confirmed before the deadline"
        );
    }
    Ok(true)
}

pub(super) struct Adapter;

impl WaylandCompositor for Adapter {
    fn detect(&self) -> bool {
        is_cosmic()
    }

    fn raise(&self, id: u64, pid: Option<u32>) -> Outcome<()> {
        if !is_cosmic() {
            return Outcome::NotApplicable;
        }
        match raise(id, pid, wayland_connection_with_timeout) {
            Ok(true) => Outcome::Done(()),
            Ok(false) => Outcome::NotApplicable,
            Err(error) => Outcome::Refused(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::Request;
    use crate::wayland::compositor::Focused;
    use crate::wayland::identity::remember_listed_windows;
    use crate::wayland::test_wire::{global_event, message, push_string, read_request, word};
    use crate::wayland::windows::tests::window;
    use cua_driver_core::desktop_state::Window;
    use std::io::Write;
    use std::os::unix::net::UnixStream;

    const TARGET: u32 = 0xff00_0000;
    const OTHER: u32 = TARGET + 1;
    const WINDOWS: u32 = 36;
    const VERSIONS: [u32; 4] = [1, 3, 4, 9];
    const IDENTIFIER: &str = "cosmic-test-target";

    fn target() -> Window {
        let id = ext_toplevel::test_register_identifier(IDENTIFIER);
        let pid = std::process::id();
        remember_listed_windows(&[window(id, Some(pid), "target")], None);
        Window { id, pid }
    }

    #[test]
    fn cosmic_refuses_foreground_input_without_trying_wlroots() {
        use crate::wayland::compositor;
        use std::os::unix::net::UnixListener;

        if std::env::var_os("CUA_TEST_CHILD").is_none() {
            let runtime = tempfile::tempdir().unwrap();
            let path = runtime.path().join("wayland-7");
            let display = UnixListener::bind(&path).unwrap();
            let (stop, stopped) = std::sync::mpsc::channel();
            let server = std::thread::spawn(move || {
                let mut sessions = Vec::new();
                for stream in display.incoming() {
                    let requests =
                        Server::default().serve(stream.unwrap(), Server::cosmic_and_wlroots);
                    // Peer discovery may open the socket without speaking Wayland.
                    if requests.syncs != 0 {
                        sessions.push(requests);
                    } else if stopped.try_recv().is_ok() {
                        break;
                    }
                }
                sessions
            });
            let test =
                "wayland::cosmic::tests::cosmic_refuses_foreground_input_without_trying_wlroots";
            let mut child = crate::test_env::child(test, runtime.path());
            child
                .env("WAYLAND_DISPLAY", "wayland-7")
                .env("XDG_CURRENT_DESKTOP", "Other:COSMIC")
                .env(crate::wayland::ENABLE_WAYLAND_ENV, "1");
            crate::test_env::assert_passes(&mut child);
            stop.send(()).unwrap();
            drop(UnixStream::connect(path).unwrap());
            let sessions = server.join().unwrap();
            assert_eq!(sessions.len(), 1, "{sessions:?}");
            assert_eq!(sessions[0].activations, [TARGET]);
            return;
        }

        let window = target();
        let req = Request::default();
        assert!(Adapter.detect());
        assert!(matches!(
            Adapter.activate(req, window.id, Some(window.pid)),
            Outcome::NotApplicable
        ));
        assert!(!Adapter.activates_by_helper());
        assert!(!compositor::activates_by_helper());
        assert!(matches!(
            Adapter.focus(req, window),
            Outcome::Done(Focused::NotListed)
        ));

        let error = compositor::focus(req, window).err().unwrap().to_string();
        assert!(
            error.starts_with("foreground_unavailable: no trusted Wayland compositor adapter"),
            "{error}"
        );
        crate::wayland::activate_window(window.id, Some(window.pid)).unwrap();
    }

    #[derive(Default, Debug)]
    struct Requests {
        syncs: usize,
        commits: usize,
        list_binds: usize,
        enumerated: u32,
        extensions: Vec<u32>,
        activations: Vec<u32>,
        destroyed: Vec<u32>,
    }

    #[derive(Default)]
    struct Server {
        registry: u32,
        list: u32,
        info: u32,
        manager: u32,
        seat: u32,
        windows: u32,
        extension: u32,
        requests: Requests,
        pending: Vec<u8>,
        stall: bool,
    }

    impl Server {
        fn cosmic_and_wlroots(&mut self) {
            match self.requests.syncs {
                1 => {
                    self.globals(VERSIONS, WINDOWS);
                    self.pending.extend(global_event(
                        self.registry,
                        5,
                        "zwlr_foreign_toplevel_manager_v1",
                        3,
                    ));
                }
                2 => self.allow_activation(),
                3 => {}
                4 => self.commit(true),
                _ => unreachable!(),
            }
        }

        fn globals(&mut self, versions: [u32; 4], windows: u32) {
            self.windows = windows;
            let interfaces = [
                "ext_foreign_toplevel_list_v1",
                "zcosmic_toplevel_info_v1",
                "zcosmic_toplevel_manager_v1",
                "wl_seat",
            ];
            for (index, (interface, version)) in interfaces.into_iter().zip(versions).enumerate() {
                if version > 0 {
                    self.pending.extend(global_event(
                        self.registry,
                        index as u32 + 1,
                        interface,
                        version,
                    ));
                }
            }
        }

        fn string(&mut self, object: u32, opcode: u16, text: &str) {
            let mut args = Vec::new();
            push_string(&mut args, text);
            self.pending.extend(message(object, opcode, &args));
        }

        fn toplevel(&mut self, id: u32, name: &str) {
            assert_ne!(self.list, 0);
            self.requests.enumerated += 1;
            self.pending
                .extend(message(self.list, 0, &id.to_ne_bytes()));
            self.string(id, 4, name);
            self.string(id, 2, "title");
            self.string(id, 3, "app");
        }

        fn ext_done(&mut self, id: u32) {
            self.pending.extend(message(id, 1, &[]));
        }

        fn capabilities(&mut self, capability: u32) {
            let array = [4u32.to_ne_bytes(), capability.to_ne_bytes()].concat();
            self.pending.extend(message(self.manager, 0, &array));
        }

        fn enumerate(&mut self) {
            self.requests.list_binds += 1;
            for i in 0..self.windows {
                if i == 0 {
                    self.toplevel(TARGET, IDENTIFIER);
                } else {
                    self.toplevel(TARGET + i, &format!("peer-{i}"));
                }
                self.ext_done(TARGET + i);
            }
        }

        fn allow_activation(&mut self) {
            assert_eq!(self.list, 0);
            self.capabilities(2);
            self.string(self.seat, 1, "seat0");
        }

        fn state(&mut self, active: bool) {
            assert_ne!(self.extension, 0);
            let mut array = Vec::from(if active { 4u32 } else { 0 }.to_ne_bytes());
            if active {
                array.extend(2u32.to_ne_bytes());
            }
            self.pending.extend(message(self.extension, 8, &array));
        }

        fn done(&mut self) {
            self.requests.commits += 1;
            self.pending.extend(message(self.info, 2, &[]));
        }

        fn commit(&mut self, active: bool) {
            self.state(active);
            self.done();
        }

        fn close(&mut self, id: u32) {
            self.pending.extend(message(id, 0, &[]));
        }

        fn serve(mut self, mut stream: UnixStream, mut sync: impl FnMut(&mut Self)) -> Requests {
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            while let Some(req) = read_request(&mut stream) {
                let object = word(&req, 0);
                match (object, word(&req, 1) & 0xffff) {
                    (1, 1) => self.registry = word(&req, 2),
                    (1, 0) => {
                        self.requests.syncs += 1;
                        sync(&mut self);
                        if self.stall {
                            continue;
                        }
                        let callback = word(&req, 2);
                        self.pending
                            .extend(message(callback, 0, &0u32.to_ne_bytes()));
                        self.pending.extend(message(1, 1, &callback.to_ne_bytes()));
                        if stream.write_all(&self.pending).is_err() {
                            break;
                        }
                        self.pending.clear();
                    }
                    (id, 0) if id == self.registry => {
                        let global = word(&req, 2) as usize - 1;
                        let new_id = word(&req, req.len() / 4 - 1);
                        let version = word(&req, req.len() / 4 - 2);
                        assert_ne!(global, 4, "unexpected wlroots foreground fallback");
                        assert_eq!(version, [1, 2, 1, 7][global]);
                        *[
                            &mut self.list,
                            &mut self.info,
                            &mut self.manager,
                            &mut self.seat,
                        ][global] = new_id;
                        if global == 0 {
                            self.enumerate();
                        }
                    }
                    (id, 1) if id == self.info => {
                        self.requests.extensions.push(word(&req, 3));
                        assert_eq!(self.extension, 0, "more than one COSMIC handle requested");
                        self.extension = word(&req, 2);
                    }
                    (id, 2) if id == self.manager => {
                        assert_eq!(word(&req, 3), self.seat);
                        assert_eq!(word(&req, 2), self.extension);
                        self.requests.activations.push(self.requests.extensions[0]);
                    }
                    (id, 0) => {
                        self.requests.destroyed.push(id);
                        if id < TARGET {
                            assert_eq!(id, self.extension);
                            self.pending.extend(message(1, 1, &id.to_ne_bytes()));
                        }
                    }
                    event => panic!("unexpected request {event:?}"),
                }
            }
            self.requests
        }
    }

    fn with_server<T>(
        sync: impl FnMut(&mut Server) + Send,
        run: impl FnOnce(Connection) -> T,
    ) -> (T, Requests) {
        let (client, server) = UnixStream::pair().unwrap();
        std::thread::scope(|scope| {
            let compositor = scope.spawn(move || Server::default().serve(server, sync));
            let result = run(Connection::from_socket(client).unwrap());
            (result, compositor.join().unwrap())
        })
    }

    fn raise_target(connection: Connection) -> Result<bool> {
        let window = target();
        raise(window.id, Some(window.pid), |_| Ok(connection))
    }

    fn supported(
        windows: u32,
        mut sync: impl FnMut(&mut Server) + Send,
    ) -> (Result<bool>, Requests) {
        with_server(
            |server| match server.requests.syncs {
                1 => server.globals(VERSIONS, windows),
                2 => server.allow_activation(),
                _ => sync(server),
            },
            raise_target,
        )
    }

    fn assert_no_enumeration(requests: &Requests, syncs: usize) {
        assert_eq!(requests.syncs, syncs);
        assert_eq!(requests.list_binds, 0);
        assert_eq!(requests.enumerated, 0);
        assert!(requests.extensions.is_empty(), "{requests:?}");
        assert!(requests.activations.is_empty(), "{requests:?}");
    }

    #[test]
    fn an_unregistered_window_never_opens_a_connection() {
        assert!(!raise(u64::MAX, None, |_| panic!("no ext identifier")).unwrap());
    }

    #[test]
    fn missing_globals_or_info_v1_skip_the_window_list() {
        for versions in [
            [0, 3, 4, 9],
            [1, 0, 4, 9],
            [1, 1, 4, 9],
            [1, 3, 0, 9],
            [1, 3, 4, 0],
        ] {
            let (result, requests) = with_server(
                |server| {
                    assert_eq!(server.requests.syncs, 1);
                    server.globals(versions, WINDOWS);
                },
                |connection| raise(target().id, None, |_| Ok(connection)),
            );
            assert!(!result.unwrap());
            assert_no_enumeration(&requests, 1);
        }
    }

    #[test]
    fn denial_or_a_synthetic_seat_skips_ownership_and_enumeration() {
        for (capability, seat) in [(None, "seat0"), (Some(1), "seat0"), (Some(2), "Cua-Agent")] {
            let (result, requests) = with_server(
                |server| match server.requests.syncs {
                    1 => server.globals(VERSIONS, WINDOWS),
                    2 => {
                        assert_eq!(server.list, 0);
                        if let Some(cap) = capability {
                            server.capabilities(cap);
                        }
                        server.string(server.seat, 1, seat);
                    }
                    _ => panic!("unnecessary sync after denial"),
                },
                |connection| raise(target().id, None, |_| Ok(connection)),
            );
            assert!(!result.unwrap());
            assert_no_enumeration(&requests, 2);
        }
    }

    #[test]
    fn removing_the_deferred_list_prevents_a_stale_bind() {
        let (result, requests) = with_server(
            |server| match server.requests.syncs {
                1 => server.globals(VERSIONS, WINDOWS),
                2 => {
                    server.allow_activation();
                    server
                        .pending
                        .extend(message(server.registry, 1, &1u32.to_ne_bytes()));
                }
                _ => unreachable!(),
            },
            raise_target,
        );
        assert!(!result.unwrap());
        assert_no_enumeration(&requests, 2);
    }

    #[test]
    fn only_a_verified_owner_can_bind_the_list() {
        let target = target();
        let unknown = ext_toplevel::test_register_identifier("cosmic-test-unverified");
        for (id, pid, reason) in [
            (target.id, None, "a target pid is required"),
            (target.id, Some(0), "a target pid is required"),
            (unknown, Some(target.pid), "cannot verify"),
            (target.id, Some(target.pid + 1), "belongs to pid"),
        ] {
            let (result, requests) = with_server(
                |server| match server.requests.syncs {
                    1 => server.globals(VERSIONS, WINDOWS),
                    2 => server.allow_activation(),
                    _ => unreachable!(),
                },
                |connection| raise(id, pid, |_| Ok(connection)),
            );
            let err = result.unwrap_err().to_string();
            assert!(
                err.starts_with("foreground_unavailable:") && err.contains(reason),
                "{err}"
            );
            assert_no_enumeration(&requests, 2);
        }
    }

    fn after_activation(mut sync: impl FnMut(&mut Server) + Send) -> (Result<bool>, Requests) {
        supported(WINDOWS, |server| {
            if server.requests.syncs == 3 {
                assert!(server.requests.extensions.is_empty());
                return;
            }
            assert_eq!(server.requests.extensions, [TARGET]);
            assert_eq!(server.requests.activations, [TARGET]);
            sync(server);
        })
    }

    #[test]
    fn extension_and_activation_share_one_flush_for_only_the_target() {
        let (result, requests) = after_activation(|server| server.commit(true));
        assert!(result.unwrap());
        assert_eq!(requests.list_binds, 1);
        assert_eq!(requests.enumerated, WINDOWS);
        assert_eq!(requests.syncs, 4);
    }

    #[test]
    fn an_initial_ext_done_can_arrive_on_the_single_extra_sync() {
        let (result, requests) = supported(0, |server| match server.requests.syncs {
            3 => {
                server.toplevel(TARGET, "unrelated");
                server.ext_done(TARGET);
                server.toplevel(OTHER, IDENTIFIER);
            }
            4 => {
                assert!(server.requests.extensions.is_empty());
                server.ext_done(OTHER);
            }
            5 => server.commit(true),
            _ => unreachable!(),
        });
        assert!(result.unwrap());
        assert_eq!(requests.extensions, [OTHER]);
        assert_eq!(requests.activations, [OTHER]);
    }

    fn assert_not_listed(result: Result<bool>, requests: &Requests) {
        let Window { id, pid } = target();
        assert_eq!(
            result.unwrap_err().to_string(),
            format!(
                "foreground_unavailable: COSMIC no longer lists window {id} for pid {pid}; \
                 no window was activated"
            )
        );
        assert_eq!(requests.syncs, 4);
        assert!(requests.extensions.is_empty());
        assert!(requests.activations.is_empty());
    }

    #[test]
    fn missing_or_uncommitted_identifiers_never_activate() {
        for pending in [false, true] {
            let (result, requests) = supported(0, |server| {
                if pending && server.requests.syncs == 3 {
                    server.toplevel(TARGET, IDENTIFIER);
                }
            });
            assert_not_listed(result, &requests);
        }
    }

    #[test]
    fn duplicate_identifiers_cannot_select_an_arbitrary_handle() {
        for commit_at in [None, Some(3), Some(4)] {
            let (result, requests) = supported(1, |server| {
                if server.requests.syncs == 3 {
                    server.toplevel(OTHER, IDENTIFIER);
                }
                if Some(server.requests.syncs) == commit_at {
                    server.ext_done(OTHER);
                }
            });
            assert_not_listed(result, &requests);
        }
    }

    #[test]
    fn a_closed_target_cannot_be_replaced_by_a_recycled_protocol_id() {
        let (result, requests) = supported(1, |server| match server.requests.syncs {
            3 => server.close(TARGET),
            4 => {
                assert_eq!(server.requests.destroyed, [TARGET]);
                server.toplevel(TARGET, "replacement");
                server.ext_done(TARGET);
            }
            _ => unreachable!(),
        });
        assert_not_listed(result, &requests);
    }

    #[test]
    fn losing_activation_or_the_primary_seat_during_enumeration_skips_the_request() {
        for withdraw_at in [3, 4] {
            for capability in [true, false] {
                let (result, requests) = supported(1, |server| {
                    if server.requests.syncs == 3 && withdraw_at == 4 {
                        server.toplevel(OTHER, "other");
                    } else if capability {
                        server.capabilities(1);
                    } else {
                        server.string(server.seat, 1, "Cua-Agent");
                    }
                });
                assert!(!result.unwrap());
                assert_eq!(requests.syncs, withdraw_at);
                assert!(requests.extensions.is_empty());
                assert!(requests.activations.is_empty());
            }
        }
    }

    #[test]
    fn throttled_state_and_quiet_refresh_fit_one_confirmation_budget() {
        // On an idle compositor only incoming syncs advance the refresh loop.
        let mut refresh = None;
        let mut dirty = true;
        let (result, requests) = after_activation(|server| {
            let last = refresh.get_or_insert_with(Instant::now);
            if last.elapsed() >= Duration::from_millis(150) {
                *last = Instant::now();
                if dirty {
                    server.state(true);
                    dirty = false;
                } else {
                    server.done();
                }
            }
        });
        assert!(result.unwrap());
        assert_eq!(requests.commits, 1);
    }

    fn assert_unconfirmed(result: Result<bool>) {
        let Window { id, pid } = target();
        assert_eq!(
            result.unwrap_err().to_string(),
            format!(
                "foreground_unavailable: COSMIC activation was requested for window {id} \
                 (pid {pid}), but not confirmed before the deadline"
            )
        );
    }

    #[test]
    fn transient_activation_reverted_before_done_never_confirms() {
        let (result, requests) = after_activation(|server| match server.requests.syncs {
            4 => server.state(true),
            5 => server.commit(false),
            _ => {}
        });
        assert_unconfirmed(result);
        assert_eq!(requests.commits, 1);
    }

    #[test]
    fn pending_deactivation_blocks_a_stale_committed_activation() {
        let (result, requests) = after_activation(|server| match server.requests.syncs {
            4 => {
                server.commit(true);
                server.state(false);
            }
            5 => server.done(),
            6 => server.commit(true),
            _ => unreachable!(),
        });
        assert!(result.unwrap());
        assert_eq!(requests.syncs, 6);
    }

    #[test]
    fn title_churn_and_ext_done_cannot_substitute_for_info_done() {
        let start = Instant::now();
        let (result, requests) = after_activation(|server| {
            server.state(true);
            server.string(TARGET, 2, &format!("frame {}", server.requests.syncs));
            server.ext_done(TARGET);
        });
        assert_unconfirmed(result);
        assert_eq!(requests.commits, 0);
        assert!(requests.syncs > 4);
        assert!(start.elapsed() >= FOCUS_CONFIRM_CAP);
    }

    #[test]
    fn target_close_discards_pending_activation_immediately() {
        let (result, requests) = after_activation(|server| {
            server.state(true);
            server.close(TARGET);
        });
        let Window { id, pid } = target();
        assert_eq!(
            result.unwrap_err().to_string(),
            format!(
                "foreground_unavailable: COSMIC window {id} for pid {pid} closed before \
                 activation was confirmed"
            )
        );
        assert_eq!(requests.syncs, 4);
        assert!(
            matches!(requests.destroyed.as_slice(), [extension, TARGET] if *extension < TARGET)
        );
    }

    #[test]
    fn withdrawn_capability_overrides_even_a_committed_activation() {
        let (result, requests) = after_activation(|server| {
            server.capabilities(1);
            server.commit(true);
        });
        let Window { id, pid } = target();
        assert_eq!(
            result.unwrap_err().to_string(),
            format!(
                "foreground_unavailable: COSMIC's toplevel manager no longer advertises \
                 the activate capability for COSMIC window {id} for pid {pid}"
            )
        );
        assert_eq!(requests.syncs, 4);
    }

    #[test]
    fn stalled_round_trips_name_cosmic_and_distinguish_a_sent_request() {
        let (result, requests) = with_server(|server| server.stall = true, raise_target);
        assert_no_enumeration(&requests, 1);
        assert_eq!(
            result.unwrap_err().to_string(),
            "foreground_unavailable: COSMIC did not answer a Wayland round trip in time; \
             no window was activated"
        );

        let (result, requests) = after_activation(|server| server.stall = true);
        assert_eq!(requests.activations, [TARGET]);
        assert_eq!(
            result.unwrap_err().to_string(),
            "foreground_unavailable: COSMIC did not answer a Wayland round trip in time; \
             activation was requested but could not be confirmed"
        );
    }

    #[test]
    fn wire_arrays_ignore_incomplete_trailing_values() {
        let bytes = [2u32.to_ne_bytes(), 10u32.to_ne_bytes()].concat();
        assert_eq!(words(&bytes[..7]).collect::<Vec<_>>(), [2]);
        assert!(words(&bytes[..3]).next().is_none());
    }
}
