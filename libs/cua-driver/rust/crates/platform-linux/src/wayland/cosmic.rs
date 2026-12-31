// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! COSMIC focus activation over `zcosmic_toplevel_manager_v1`.
//!
//! COSMIC exposes no `zwlr_foreign_toplevel_manager_v1`, so the generic
//! wlroots focus route cannot raise a window for focus-bound input. Its own
//! taskbar protocol (`zcosmic_toplevel_manager_v1.activate`, paired with a
//! `zcosmic_toplevel_handle_v1` obtained from `zcosmic_toplevel_info_v1` for
//! one `ext_foreign_toplevel_handle_v1`) is the target-addressable activation
//! adapter: activate window `window_id`, confirm its `activated` state through
//! read-back, and restore the previously active toplevel afterwards.
//!
//! Window ids come from the shared identity registry: every native toplevel's
//! `ext_foreign_toplevel_list_v1.identifier` names it
//! ([`ext_toplevel::identifier_for`]), so a fresh connection finds the exact
//! toplevel again without title matching.

use std::collections::HashMap;
use std::time::Instant;

use cua_driver_core::desktop_state::Window;
use wayland_client::protocol::wl_seat::WlSeat;
use wayland_client::{event_created_child, Connection, Dispatch, Proxy, QueueHandle};

use super::compositor::{Focused, WaylandCompositor, FOCUS_CONFIRM_CAP};
use super::connection::{client_state, Client, Global, Globals};
use super::ext_toplevel;
use super::{is_inject_mode, is_wayland};
use crate::input::Request;
use crate::routes::Outcome;

use wayland_protocols::ext::foreign_toplevel_list::v1::client::{
    ext_foreign_toplevel_handle_v1::{self as ext_handle, ExtForeignToplevelHandleV1},
    ext_foreign_toplevel_list_v1::{
        self as ext_list, ExtForeignToplevelListV1, EVT_TOPLEVEL_OPCODE,
    },
};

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

/// Whether this session is a COSMIC desktop we can address through its own
/// toplevel protocols. Other Wayland compositors (and the nested
/// cua-compositor) must not take this route even when they advertise the
/// generic ext protocols.
fn is_cosmic() -> bool {
    if !is_wayland() || is_inject_mode() {
        return false;
    }
    std::env::var("XDG_CURRENT_DESKTOP").is_ok_and(|desktop| {
        desktop
            .split(':')
            .any(|part| part.eq_ignore_ascii_case("COSMIC"))
    })
}

#[derive(Default)]
struct ForeignRecord {
    identifier: String,
    title: String,
    app_id: String,
}

#[derive(Default)]
struct State {
    seats: super::primary_seat::Seats<WlSeat>,
    ext_manager: Option<ExtForeignToplevelListV1>,
    info: Option<ZcosmicToplevelInfoV1>,
    manager: Option<ZcosmicToplevelManagerV1>,
    capabilities: Option<Vec<u32>>,
    ext_handles: HashMap<u32, ExtForeignToplevelHandleV1>,
    foreign: HashMap<u32, ForeignRecord>,
    /// ext handle protocol id -> cosmic extension handle
    cosmic_handles: HashMap<u32, ZcosmicToplevelHandleV1>,
    /// cosmic handle protocol id -> ext handle protocol id
    cosmic_to_ext: HashMap<u32, u32>,
    /// cosmic handle protocol id -> last announced state values
    cosmic_states: HashMap<u32, Vec<u32>>,
}

impl Globals for State {
    fn global(&mut self, global: Global<'_, Self>) {
        global.bind_to(&mut self.ext_manager, 1);
        // Version 1 creates its own handles instead of extending the ext list.
        if global.version() >= 2 {
            global.bind_to(&mut self.info, 2);
        }
        global.bind_to(&mut self.manager, 1);
        if let Some(seat) = global.bind(7) {
            self.seats.add(seat);
        }
    }
}

client_state!(State, seats);

impl Dispatch<ExtForeignToplevelListV1, ()> for State {
    fn event(
        _state: &mut Self,
        _: &ExtForeignToplevelListV1,
        _event: ext_list::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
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
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let pid = handle.id().protocol_id();
        match event {
            ext_handle::Event::Title { title } => {
                state.foreign.entry(pid).or_default().title = title;
            }
            ext_handle::Event::AppId { app_id } => {
                state.foreign.entry(pid).or_default().app_id = app_id;
            }
            ext_handle::Event::Identifier { identifier } => {
                state.ext_handles.insert(pid, handle.clone());
                state.foreign.entry(pid).or_default().identifier = identifier;
            }
            ext_handle::Event::Done => {
                if !state.cosmic_handles.contains_key(&pid) {
                    if let (Some(info), Some(ext_handle)) =
                        (state.info.clone(), state.ext_handles.get(&pid).cloned())
                    {
                        let cosmic = info.get_cosmic_toplevel(&ext_handle, qh, ());
                        state.cosmic_to_ext.insert(cosmic.id().protocol_id(), pid);
                        state.cosmic_handles.insert(pid, cosmic);
                    }
                }
            }
            ext_handle::Event::Closed => {
                state.foreign.remove(&pid);
                state.ext_handles.remove(&pid);
                if let Some(cosmic) = state.cosmic_handles.remove(&pid) {
                    let cosmic_id = cosmic.id().protocol_id();
                    state.cosmic_to_ext.remove(&cosmic_id);
                    state.cosmic_states.remove(&cosmic_id);
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<ZcosmicToplevelHandleV1, ()> for State {
    fn event(
        state: &mut Self,
        handle: &ZcosmicToplevelHandleV1,
        event: cosmic_handle::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let cosmic_handle::Event::State { state: raw } = event {
            let values = raw
                .chunks_exact(4)
                .map(|b| u32::from_ne_bytes([b[0], b[1], b[2], b[3]]))
                .collect();
            state
                .cosmic_states
                .insert(handle.id().protocol_id(), values);
        }
    }
}

impl Dispatch<ZcosmicToplevelInfoV1, ()> for State {
    fn event(
        _state: &mut Self,
        _: &ZcosmicToplevelInfoV1,
        _event: cosmic_info::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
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
        state.capabilities = Some(
            capabilities
                .chunks_exact(4)
                .map(|b| u32::from_ne_bytes([b[0], b[1], b[2], b[3]]))
                .collect(),
        );
    }
}

impl State {
    fn ext_pid_for_identifier(&self, identifier: &str) -> Option<u32> {
        self.foreign
            .iter()
            .find_map(|(pid, record)| (record.identifier == identifier).then_some(*pid))
    }

    fn is_activated(&self, ext_pid: u32) -> bool {
        let Some(cosmic) = self.cosmic_handles.get(&ext_pid) else {
            return false;
        };
        self.cosmic_states
            .get(&cosmic.id().protocol_id())
            .is_some_and(|states| states.contains(&STATE_ACTIVATED))
    }

    fn active_identifier(&self) -> Option<String> {
        self.foreign
            .iter()
            .find_map(|(pid, record)| self.is_activated(*pid).then(|| record.identifier.clone()))
    }

    fn activate_allowed(&self) -> bool {
        self.capabilities
            .as_ref()
            .is_some_and(|caps| caps.contains(&CAPABILITY_ACTIVATE))
    }
}

/// Open a fresh COSMIC toplevel connection and drain the initial
/// enumeration: globals, ext toplevels with identifiers, the cosmic
/// extension handles created for each of them, and their initial states.
fn open_client(deadline: Option<Instant>) -> anyhow::Result<Client<State>> {
    let connection = Connection::connect_to_env().map_err(|error| {
        anyhow::anyhow!(
            "foreground_unavailable: could not connect to the Wayland display to activate a COSMIC window: {error}; no input was sent"
        )
    })?;
    let mut client = Client::open(connection, State::default(), deadline)?;
    client.roundtrips(4, deadline)?;
    Ok(client)
}

fn create_cosmic_handle(
    client: &mut Client<State>,
    ext_pid: u32,
) -> anyhow::Result<ZcosmicToplevelHandleV1> {
    if let Some(handle) = client.state.cosmic_handles.get(&ext_pid) {
        return Ok(handle.clone());
    }
    let info = client.state.info.clone().ok_or_else(|| {
        anyhow::anyhow!(
            "foreground_unavailable: COSMIC exposes no zcosmic_toplevel_info_v1 to activate a window; no input was sent"
        )
    })?;
    let ext_handle = client.state.ext_handles.get(&ext_pid).cloned().ok_or_else(|| {
        anyhow::anyhow!(
            "foreground_unavailable: the COSMIC toplevel closed before it could be activated; no input was sent"
        )
    })?;
    let handle = info.get_cosmic_toplevel(&ext_handle, &client.qh(), ());
    client
        .state
        .cosmic_to_ext
        .insert(handle.id().protocol_id(), ext_pid);
    client.state.cosmic_handles.insert(ext_pid, handle.clone());
    Ok(handle)
}

/// Ask COSMIC to activate `ext_pid` and wait for read-back to confirm the
/// `activated` state before `deadline`.
fn activate_and_confirm(
    client: &mut Client<State>,
    seat: &WlSeat,
    ext_pid: u32,
    deadline: Instant,
    label: &str,
) -> anyhow::Result<()> {
    if !client.state.activate_allowed() {
        anyhow::bail!(
            "foreground_unavailable: COSMIC's toplevel manager advertises no activate capability; refusing input to {label}; no input was sent"
        );
    }
    let manager = client.state.manager.clone().ok_or_else(|| {
        anyhow::anyhow!(
            "foreground_unavailable: COSMIC exposes no zcosmic_toplevel_manager_v1 to activate {label}; no input was sent"
        )
    })?;
    let handle = create_cosmic_handle(client, ext_pid)?;
    if Instant::now() >= deadline {
        anyhow::bail!(
            "foreground_unavailable: action deadline expired before activating {label}; no input was sent"
        );
    }
    manager.activate(&handle, seat);
    let confirmed = cua_driver_core::desktop_state::foreground::confirm(
        deadline,
        |limit| -> anyhow::Result<bool> {
            client.roundtrip(Some(limit))?;
            Ok(client.state.is_activated(ext_pid))
        },
    )?;
    if confirmed {
        Ok(())
    } else {
        let active = client
            .state
            .active_identifier()
            .unwrap_or_else(|| "none".to_owned());
        anyhow::bail!(
            "foreground_unavailable: COSMIC did not confirm activation of {label} (active: {active}); no input was sent"
        )
    }
}

/// One foreground transaction over a live COSMIC toplevel connection, which
/// keeps the connection-local protocol ids stable from save through restore.
struct Session {
    client: Client<State>,
    seat: WlSeat,
    identifier: String,
    ext_pid: u32,
    window_id: u64,
    pid: u32,
}

impl Session {
    fn open(pid: u32, window_id: u64, deadline: Instant) -> anyhow::Result<Option<Self>> {
        let Some(identifier) = ext_toplevel::identifier_for(window_id) else {
            return Ok(None);
        };
        let client = open_client(Some(deadline))?;
        if client.state.manager.is_none() || client.state.info.is_none() {
            return Ok(None);
        }
        if pid != 0 && crate::proc_fs::process_instance_id(pid).is_none() {
            anyhow::bail!(
                "foreground_unavailable: pid {pid} is no longer running; no input was sent"
            );
        }
        if pid != 0 {
            if let crate::wlr_foreign_toplevel::PidOwnership::Mismatch { owner_pid } =
                super::identity::listed_pid_ownership(pid, window_id)
            {
                let owner = owner_pid
                    .map(|owner| format!("belongs to pid {owner}"))
                    .unwrap_or_else(|| "is not owned by a live process".to_owned());
                anyhow::bail!(
                    "foreground_unavailable: COSMIC window {window_id} {owner}, not pid {pid}; no input was sent"
                );
            }
        }
        let Some(ext_pid) = client.state.ext_pid_for_identifier(&identifier) else {
            anyhow::bail!(
                "foreground_unavailable: COSMIC no longer lists window {window_id} for pid {pid}; no input was sent"
            );
        };
        let Some(seat) = client.state.seats.selected() else {
            anyhow::bail!(
                "foreground_unavailable: COSMIC exposes no wl_seat to activate window {window_id} for pid {pid}; no input was sent"
            );
        };
        Ok(Some(Self {
            client,
            seat,
            identifier,
            ext_pid,
            window_id,
            pid,
        }))
    }

    /// Refresh live state and say whether the target must be activated (and
    /// which prior toplevel identifier to restore afterwards).
    fn save(&mut self, deadline: Instant) -> anyhow::Result<Option<Option<String>>> {
        self.client.roundtrip(Some(deadline))?;
        let Some(ext_pid) = self.client.state.ext_pid_for_identifier(&self.identifier) else {
            anyhow::bail!(
                "foreground_unavailable: COSMIC window {} for pid {} closed before activation; no input was sent",
                self.window_id,
                self.pid
            );
        };
        self.ext_pid = ext_pid;
        if self.client.state.is_activated(ext_pid) {
            return Ok(None);
        }
        Ok(Some(self.client.state.active_identifier()))
    }

    fn focus(&mut self, deadline: Instant) -> anyhow::Result<()> {
        let label = format!("COSMIC window {} for pid {}", self.window_id, self.pid);
        activate_and_confirm(&mut self.client, &self.seat, self.ext_pid, deadline, &label)
    }

    fn restore(&mut self, prior: Option<String>, deadline: Instant) -> anyhow::Result<()> {
        let Some(identifier) = prior else {
            return Ok(());
        };
        self.client.roundtrip(Some(deadline))?;
        let Some(ext_pid) = self.client.state.ext_pid_for_identifier(&identifier) else {
            return Ok(());
        };
        if self.client.state.is_activated(ext_pid) {
            return Ok(());
        }
        let label = format!("prior COSMIC toplevel {identifier}");
        activate_and_confirm(&mut self.client, &self.seat, ext_pid, deadline, &label)
    }
}

/// The COSMIC taskbar protocol as a [`WaylandCompositor`]: verified window
/// activation through `zcosmic_toplevel_manager_v1`.
pub(super) struct Adapter;

impl WaylandCompositor for Adapter {
    fn detect(&self) -> bool {
        is_cosmic()
    }

    fn activate(&self, req: Request<'_>, id: u64, pid: Option<u32>) -> Outcome<()> {
        if !is_cosmic() {
            return Outcome::NotApplicable;
        }
        match activate(req, id, pid) {
            Ok(true) => Outcome::Done(()),
            Ok(false) => Outcome::NotApplicable,
            Err(error) => Outcome::Refused(error),
        }
    }

    fn focus(&self, req: Request<'_>, target: Window) -> Outcome<Focused> {
        if !is_cosmic() {
            return Outcome::NotApplicable;
        }
        let confirm = || req.deadline(FOCUS_CONFIRM_CAP);
        let session = match Session::open(target.pid, target.id, confirm()) {
            Ok(Some(session)) => session,
            Ok(None) => return Outcome::NotApplicable,
            Err(error) => return Outcome::Refused(error),
        };
        crate::interaction::take_focus(
            session,
            |session| session.save(confirm()),
            |session, _| session.focus(confirm()),
            |session, prior, cleanup| session.restore(prior, cleanup),
        )
        .map(Focused::Held)
        .into()
    }

    fn activates_by_helper(&self) -> bool {
        is_cosmic()
    }
}

/// Ask COSMIC to activate the toplevel `id` names and wait for it to say so.
/// `false` when the protocol, a seat or the toplevel is missing.
fn activate(req: Request<'_>, id: u64, pid: Option<u32>) -> anyhow::Result<bool> {
    let Some(identifier) = ext_toplevel::identifier_for(id) else {
        return Ok(false);
    };
    let deadline = req.deadline(FOCUS_CONFIRM_CAP);
    if let Some(pid) = pid.filter(|pid| *pid != 0) {
        if crate::proc_fs::process_instance_id(pid).is_none() {
            anyhow::bail!(
                "foreground_unavailable: pid {pid} is no longer running; no input was sent"
            );
        }
        if let crate::wlr_foreign_toplevel::PidOwnership::Mismatch { owner_pid } =
            super::identity::listed_pid_ownership(pid, id)
        {
            let owner = owner_pid
                .map(|owner| format!("belongs to pid {owner}"))
                .unwrap_or_else(|| "is not owned by a live process".to_owned());
            anyhow::bail!(
                "foreground_unavailable: COSMIC window {id} {owner}, not pid {pid}; no input was sent"
            );
        }
    }
    let mut client = open_client(Some(deadline))?;
    if client.state.manager.is_none() || client.state.info.is_none() {
        return Ok(false);
    }
    let Some(seat) = client.state.seats.selected() else {
        return Ok(false);
    };
    if !client.state.activate_allowed() {
        return Ok(false);
    }
    let Some(ext_pid) = client.state.ext_pid_for_identifier(&identifier) else {
        anyhow::bail!(
            "foreground_unavailable: COSMIC no longer lists window {id}; no input was sent"
        );
    };
    let label = format!("COSMIC window {id}");
    activate_and_confirm(&mut client, &seat, ext_pid, deadline, &label)?;
    Ok(true)
}
