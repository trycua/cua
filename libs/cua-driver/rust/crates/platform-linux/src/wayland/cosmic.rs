// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! COSMIC focus activation over `zcosmic_toplevel_manager_v1`.
//!
//! The shared registry maps a driver's window id back to the compositor's
//! stable ext identifier. After verifying its owner, extend that handle
//! with COSMIC's taskbar protocol and confirm focus from a committed batch.
//! Foreground transactions keep the same connection for save and restore.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use cua_driver_core::desktop_state::{foreground, Window};
use wayland_client::protocol::wl_seat::WlSeat;
use wayland_client::{event_created_child, Connection, Dispatch, Proxy, QueueHandle};

use wayland_protocols::ext::foreign_toplevel_list::v1::client::{
    ext_foreign_toplevel_handle_v1::{self as ext_handle, ExtForeignToplevelHandleV1},
    ext_foreign_toplevel_list_v1::{
        self as ext_list, ExtForeignToplevelListV1, EVT_TOPLEVEL_OPCODE,
    },
};

use super::compositor::{Focused, WaylandCompositor, FOCUS_CONFIRM_CAP};
use super::compositor_peer::{declares_desktop, wayland_connection_with_timeout};
use super::connection::{client_state, Client, Global, Globals, RoundTripTimedOut};
use super::ext_toplevel;
use super::{is_inject_mode, is_wayland};
use crate::input::Request;
use crate::routes::Outcome;
use crate::wlr_foreign_toplevel::{
    active_summary, check_activation, format_resolve_error, plan_restore, plan_save,
    verify_pid_ownership, ActivationState, LiveToplevel, RestorePlan, SavePlan,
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

fn is_cosmic() -> bool {
    is_wayland() && !is_inject_mode() && declares_desktop("COSMIC")
}

#[derive(Default)]
struct PendingExt {
    identifier: Option<String>,
    title: Option<String>,
    app_id: Option<String>,
}

struct CosmicHandle {
    proxy: ZcosmicToplevelHandleV1,
    // None until an info.done has included this handle's state.
    committed_state: Option<bool>,
}

#[derive(Default)]
struct State {
    seats: super::primary_seat::Seats<WlSeat>,
    ext_manager: Option<ExtForeignToplevelListV1>,
    info: Option<ZcosmicToplevelInfoV1>,
    manager: Option<ZcosmicToplevelManagerV1>,
    capabilities: Option<Vec<u32>>,
    // ext protocol ids are valid only while their handles are alive.
    ext_handles: HashMap<u32, ExtForeignToplevelHandleV1>,
    pending_ext: HashMap<u32, PendingExt>,
    identifiers: HashMap<u32, String>,
    toplevels: HashMap<u32, LiveToplevel>,
    cosmic_handles: HashMap<u32, CosmicHandle>,
    cosmic_to_ext: HashMap<u32, u32>,
    // COSMIC has one commit boundary for all extension handles.
    pending_cosmic_states: HashMap<u32, bool>,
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
        state: &mut Self,
        list: &ExtForeignToplevelListV1,
        event: ext_list::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_list::Event::Toplevel { toplevel } => state.track(&toplevel),
            ext_list::Event::Finished => {
                state.ext_manager = None;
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
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let id = handle.id().protocol_id();
        state.track(handle);
        match event {
            ext_handle::Event::Title { title } => {
                state.pending_ext.entry(id).or_default().title = Some(title);
            }
            ext_handle::Event::AppId { app_id } => {
                state.pending_ext.entry(id).or_default().app_id = Some(app_id);
            }
            ext_handle::Event::Identifier { identifier } => {
                state.pending_ext.entry(id).or_default().identifier = Some(identifier);
            }
            ext_handle::Event::Done => state.commit_ext(id),
            ext_handle::Event::Closed => state.close(id),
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
            let id = handle.id().protocol_id();
            if state.cosmic_to_ext.contains_key(&id) {
                let activated = words(&raw).any(|value| value == STATE_ACTIVATED);
                state.pending_cosmic_states.insert(id, activated);
            }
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
        if let cosmic_info::Event::Done = event {
            state.commit_cosmic();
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
        state.capabilities = Some(words(&capabilities).collect());
    }
}

fn words(raw: &[u8]) -> impl Iterator<Item = u32> + '_ {
    raw.chunks_exact(4)
        .map(|bytes| u32::from_ne_bytes(bytes.try_into().expect("four-byte word")))
}

impl State {
    fn track(&mut self, handle: &ExtForeignToplevelHandleV1) {
        let id = handle.id().protocol_id();
        if let std::collections::hash_map::Entry::Vacant(entry) = self.ext_handles.entry(id) {
            // The server may reuse an id after the old handle was destroyed.
            self.toplevels.remove(&id);
            self.identifiers.remove(&id);
            self.pending_ext.insert(id, PendingExt::default());
            entry.insert(handle.clone());
        }
    }

    fn commit_ext(&mut self, id: u32) {
        let Some(pending) = self.pending_ext.remove(&id) else {
            return;
        };
        // A peer's first ext.done may follow its first COSMIC batch.
        let toplevel = self.toplevels.entry(id).or_insert_with(|| LiveToplevel {
            protocol_id: id,
            activated: self
                .cosmic_handles
                .get(&id)
                .and_then(|handle| handle.committed_state)
                .unwrap_or(false),
            ..LiveToplevel::default()
        });
        if let Some(identifier) = pending.identifier {
            self.identifiers.insert(id, identifier);
        }
        if let Some(title) = pending.title {
            toplevel.title = title;
        }
        if let Some(app_id) = pending.app_id {
            toplevel.app_id = app_id;
        }
    }

    fn close(&mut self, id: u32) {
        let toplevel = self.toplevels.entry(id).or_default();
        toplevel.protocol_id = id;
        toplevel.closed = true;
        toplevel.activated = false;
        self.pending_ext.remove(&id);
        self.identifiers.remove(&id);
        if let Some(handle) = self.cosmic_handles.remove(&id) {
            let cosmic_id = handle.proxy.id().protocol_id();
            self.cosmic_to_ext.remove(&cosmic_id);
            self.pending_cosmic_states.remove(&cosmic_id);
            handle.proxy.destroy();
        }
        if let Some(handle) = self.ext_handles.remove(&id) {
            handle.destroy();
        }
    }

    fn commit_cosmic(&mut self) {
        for (cosmic_id, activated) in self.pending_cosmic_states.drain() {
            let id = self.cosmic_to_ext[&cosmic_id];
            if let Some(handle) = self.cosmic_handles.get_mut(&id) {
                handle.committed_state = Some(activated);
            }
            if let Some(toplevel) = self.toplevels.get_mut(&id) {
                toplevel.activated = activated;
            }
        }
    }

    fn ext_pid_for_identifier(&self, identifier: &str) -> Option<u32> {
        let mut matches = self
            .identifiers
            .iter()
            .filter_map(|(&id, name)| (name == identifier).then_some(id));
        let id = matches.next()?;
        matches.next().is_none().then_some(id)
    }

    fn has_globals(&self) -> bool {
        self.ext_manager.is_some()
            && self.info.is_some()
            && self.manager.is_some()
            && self.seats.selected().is_some()
    }

    fn activate_allowed(&self) -> bool {
        self.capabilities
            .as_ref()
            .is_some_and(|caps| caps.contains(&CAPABILITY_ACTIVATE))
    }

    fn activation_manager(&self, label: &str) -> Result<&ZcosmicToplevelManagerV1> {
        self.manager
            .as_ref()
            .filter(|_| self.activate_allowed())
            .ok_or_else(|| {
                anyhow!(
                    "COSMIC's toplevel manager no longer advertises the activate capability \
                     for {label}"
                )
            })
    }

    fn awaiting_commit(&self, handle: &CosmicHandle) -> bool {
        handle.committed_state.is_none()
            || self
                .pending_cosmic_states
                .contains_key(&handle.proxy.id().protocol_id())
    }

    fn activation(&self, id: u32) -> ActivationState {
        let (Some(handle), Some(toplevel)) =
            (self.cosmic_handles.get(&id), self.toplevels.get(&id))
        else {
            return ActivationState::Closed;
        };
        if self.awaiting_commit(handle) {
            return ActivationState::Pending;
        }
        check_activation(id, std::slice::from_ref(toplevel))
    }

    fn unsettled_focus(&self, target: u32, prior: u32) -> bool {
        // Windows mapped since enumeration have no extension, so we cannot rule
        // out a switch to one of them. This includes recycled protocol ids.
        self.ext_handles
            .keys()
            .any(|id| !self.cosmic_handles.contains_key(id))
            || self
                .pending_cosmic_states
                .iter()
                .any(|(cosmic_id, &active)| {
                    let id = self.cosmic_to_ext[cosmic_id];
                    active && id != target && id != prior
                })
    }

    fn snapshot(&self) -> Vec<LiveToplevel> {
        self.toplevels.values().cloned().collect()
    }
}

fn unanswered_restore(error: anyhow::Error) -> anyhow::Error {
    if error.is::<RoundTripTimedOut>() {
        anyhow!("COSMIC did not answer a Wayland round trip in time")
    } else {
        anyhow!("{error:#}")
    }
}

fn unanswered_pre_input(error: anyhow::Error) -> anyhow::Error {
    anyhow!(
        "foreground_unavailable: {}; no input was sent",
        unanswered_restore(error)
    )
}

/// The probe stops after globals on unsupported desktops, or after the seat
/// names and capabilities on denied ones. Neither step creates extensions.
fn open_client(
    deadline: Instant,
    connect: impl FnOnce(Duration) -> Result<Connection>,
) -> Result<Option<Client<State>>> {
    let connection = connect(deadline.saturating_duration_since(Instant::now()))
        .context("could not connect to the Wayland display to activate a COSMIC window")
        .map_err(unanswered_pre_input)?;
    let mut client =
        Client::open(connection, State::default(), Some(deadline)).map_err(unanswered_pre_input)?;
    if !client.state.has_globals() {
        return Ok(None);
    }
    client
        .roundtrip(Some(deadline))
        .map_err(unanswered_pre_input)?;
    Ok((client.state.has_globals() && client.state.activate_allowed()).then_some(client))
}

fn probe_activation(connect: impl FnOnce(Duration) -> Result<Connection>) -> bool {
    open_client(foreground::operation_deadline(FOCUS_CONFIRM_CAP), connect)
        .is_ok_and(|client| client.is_some())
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
        client.roundtrip(Some(limit))?;
        answered = true;
        ready(&client.state)
    })
}

enum ConfirmOutcome {
    Confirmed,
    TimedOut,
    Closed,
}

/// All extension handles stay on one connection from enumeration to restore.
struct Session {
    client: Client<State>,
    ext_pid: u32,
    target: Window,
}

impl Session {
    fn resolve(
        target: Window,
        deadline: Instant,
        connect: impl FnOnce(Duration) -> Result<Connection>,
    ) -> Result<Option<Self>> {
        let Window { pid, id } = target;
        let Some(identifier) = ext_toplevel::identifier_for(id) else {
            return Ok(None);
        };
        let Some(mut client) = open_client(deadline, connect)? else {
            return Ok(None);
        };
        verify_pid_ownership(pid, id, super::identity::listed_pid_ownership(pid, id))?;
        let mut ext_pid = client.state.ext_pid_for_identifier(&identifier);
        if !client.state.pending_ext.is_empty() || ext_pid.is_none() {
            client
                .roundtrip(Some(deadline))
                .map_err(unanswered_pre_input)?;
            if !client.state.has_globals() || !client.state.activate_allowed() {
                return Ok(None);
            }
            ext_pid = client.state.ext_pid_for_identifier(&identifier);
        }
        let ext_pid = ext_pid.ok_or_else(|| {
            anyhow!(
                "foreground_unavailable: COSMIC no longer lists window {id} for pid {pid}; \
                 no input was sent"
            )
        })?;
        Ok(Some(Self {
            client,
            ext_pid,
            target,
        }))
    }

    fn request_handles(&mut self, include_peers: bool) {
        let qh = self.client.qh();
        let state = &mut self.client.state;
        let info = state.info.as_ref().expect("checked during the probe");
        // Request the target last so its first committed state covers the
        // requests for the peers whose focus we may need to restore.
        let peers = state
            .ext_handles
            .keys()
            .copied()
            .filter(|&id| include_peers && id != self.ext_pid);
        for id in peers.chain(std::iter::once(self.ext_pid)) {
            let proxy = info.get_cosmic_toplevel(&state.ext_handles[&id], &qh, ());
            state.cosmic_to_ext.insert(proxy.id().protocol_id(), id);
            state.cosmic_handles.insert(
                id,
                CosmicHandle {
                    proxy,
                    committed_state: None,
                },
            );
        }
    }

    fn open(
        target: Window,
        deadline: Instant,
        connect: impl FnOnce(Duration) -> Result<Connection>,
    ) -> Result<Option<Self>> {
        let Some(mut session) = Self::resolve(target, deadline, connect)? else {
            return Ok(None);
        };
        session.request_handles(true);
        session.wait_for_state(deadline, |_, target| target.committed_state.is_some())?;
        Ok(Some(session))
    }

    fn wait_for_state(
        &mut self,
        deadline: Instant,
        ready: impl Fn(&State, &CosmicHandle) -> bool,
    ) -> Result<()> {
        let committed = confirm_state(&mut self.client, deadline, |state| {
            let handle = state.cosmic_handles.get(&self.ext_pid).ok_or_else(|| {
                anyhow!("COSMIC window {} closed before activation", self.target.id)
            })?;
            Ok(ready(state, handle))
        })
        .map_err(unanswered_pre_input)?;
        if !committed {
            bail!(
                "foreground_unavailable: COSMIC did not commit toplevel state before the \
                 deadline for window {}; no input was sent",
                self.target.id
            );
        }
        Ok(())
    }

    fn save(&mut self, deadline: Instant) -> Result<Option<Option<u32>>> {
        self.wait_for_state(deadline, |state, _| {
            state.pending_cosmic_states.is_empty()
                && state.cosmic_handles.iter().all(|(id, handle)| {
                    handle.committed_state.is_some() && state.toplevels.contains_key(id)
                })
        })?;
        let snapshot = self.client.state.snapshot();
        let plan = plan_save(self.ext_pid, &snapshot).map_err(|error| {
            anyhow!(format_resolve_error(self.target.pid, self.target.id, error))
        })?;
        Ok(match plan {
            SavePlan::AlreadyFocused => None,
            SavePlan::NeedsActivation { prior } => Some(prior),
        })
    }

    fn focus(&mut self, deadline: Instant) -> Result<()> {
        let label = format!(
            "COSMIC window {} for pid {}",
            self.target.id, self.target.pid
        );
        let outcome = self
            .activate_and_confirm(self.ext_pid, deadline, &label)
            .map_err(unanswered_pre_input)?;
        match outcome {
            ConfirmOutcome::Confirmed => Ok(()),
            ConfirmOutcome::Closed => bail!(
                "foreground_unavailable: {label} closed before activation was confirmed; \
                 no input was sent"
            ),
            ConfirmOutcome::TimedOut => {
                let state = &self.client.state;
                if state
                    .cosmic_handles
                    .get(&self.ext_pid)
                    .is_some_and(|handle| state.awaiting_commit(handle))
                {
                    bail!(
                        "foreground_unavailable: COSMIC did not commit toplevel state before \
                         the deadline for {label}; no input was sent"
                    );
                }
                let active = active_summary(&state.snapshot());
                bail!(
                    "foreground_unavailable: COSMIC did not confirm activation of {label} \
                     (active: {active}); no input was sent"
                );
            }
        }
    }

    fn restore(&mut self, prior: Option<u32>, deadline: Instant) -> Result<()> {
        if prior.is_none() {
            return Ok(());
        }
        self.client
            .roundtrip(Some(deadline))
            .map_err(unanswered_restore)?;
        let state = &self.client.state;
        let RestorePlan::Activate(id) = plan_restore(self.ext_pid, prior, &state.snapshot()) else {
            return Ok(());
        };
        if state.unsettled_focus(self.ext_pid, id) {
            return Ok(());
        }
        let label = format!("prior COSMIC toplevel {id}");
        match self
            .activate_and_confirm(id, deadline, &label)
            .map_err(unanswered_restore)?
        {
            ConfirmOutcome::Confirmed | ConfirmOutcome::Closed => Ok(()),
            ConfirmOutcome::TimedOut => {
                let active = active_summary(&self.client.state.snapshot());
                bail!("COSMIC did not confirm activation of {label} (active: {active})");
            }
        }
    }

    // Leave errors stage-neutral until the caller knows whether input has run.
    fn activate_and_confirm(
        &mut self,
        id: u32,
        deadline: Instant,
        label: &str,
    ) -> Result<ConfirmOutcome> {
        let state = &self.client.state;
        let Some(handle) = state.cosmic_handles.get(&id) else {
            return Ok(ConfirmOutcome::Closed);
        };
        let manager = state.activation_manager(label)?;
        let seat = state
            .seats
            .selected()
            .context("COSMIC no longer exposes a primary seat")?;
        if Instant::now() >= deadline {
            bail!("action deadline expired before activating {label}");
        }
        manager.activate(&handle.proxy, &seat);
        let mut closed = false;
        let confirmed = confirm_state(&mut self.client, deadline, |state| {
            let activation = state.activation(id);
            if activation == ActivationState::Closed {
                closed = true;
                return Ok(true);
            }
            state.activation_manager(label)?;
            Ok(activation == ActivationState::Confirmed)
        })?;
        Ok(if closed {
            ConfirmOutcome::Closed
        } else if confirmed {
            ConfirmOutcome::Confirmed
        } else {
            ConfirmOutcome::TimedOut
        })
    }
}

/// A one-shot activation has a single deadline. Flush the extension request
/// and activate together, without waiting for a separate baseline refresh.
fn activate(
    req: Request<'_>,
    id: u64,
    pid: Option<u32>,
    connect: impl FnOnce(Duration) -> Result<Connection>,
) -> Result<bool> {
    let pid = req
        .target
        .filter(|t| t.id == id)
        .map(|t| t.pid)
        .or(pid)
        .unwrap_or(0);
    let deadline = req.deadline(FOCUS_CONFIRM_CAP);
    let Some(mut session) = Session::resolve(Window { pid, id }, deadline, connect)? else {
        return Ok(false);
    };
    session.request_handles(false);
    session.focus(deadline)?;
    Ok(true)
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
        match activate(req, id, pid, wayland_connection_with_timeout) {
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
        let session = match Session::open(target, confirm(), wayland_connection_with_timeout) {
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
        is_cosmic() && probe_activation(wayland_connection_with_timeout)
    }
}
