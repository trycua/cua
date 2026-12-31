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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wayland::identity::remember_listed_windows;
    use crate::wayland::test_wire::{global_event, message, push_string, read_request, word};
    use crate::wayland::windows::tests::window;
    use std::io::Write;
    use std::os::unix::net::UnixStream;

    const TARGET: u32 = 0xff00_0000;
    const PRIOR: u32 = TARGET + 1;
    const THIRD: u32 = TARGET + 2;
    const IDENTIFIER: &str = "cosmic-test-target";
    const VERSIONS: [u32; 4] = [1, 3, 4, 9];

    fn target() -> Window {
        let id = ext_toplevel::test_register_identifier(IDENTIFIER);
        let pid = std::process::id();
        remember_listed_windows(&[window(id, Some(pid), "target")], None);
        Window { id, pid }
    }

    fn deadline() -> Instant {
        Instant::now() + FOCUS_CONFIRM_CAP
    }

    #[derive(Default, Debug)]
    struct Requests {
        syncs: usize,
        commits: usize,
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
        handles: HashMap<u32, u32>,
        requests: Requests,
        pending: Vec<u8>,
        stall: bool,
    }

    impl Server {
        fn globals(&mut self, versions: [u32; 4]) {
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

        fn enumerate(&mut self, capability: Option<u32>, seat: &str) {
            if let Some(cap) = capability {
                self.capabilities(cap);
            }
            self.string(self.seat, 1, seat);
            for (id, name) in [(TARGET, IDENTIFIER), (PRIOR, "prior"), (THIRD, "third")] {
                self.toplevel(id, name);
                self.ext_done(id);
            }
        }

        fn state(&mut self, ext: u32, active: bool) {
            let mut array = Vec::from(if active { 4u32 } else { 0 }.to_ne_bytes());
            if active {
                array.extend(2u32.to_ne_bytes());
            }
            self.pending.extend(message(self.handles[&ext], 8, &array));
        }

        fn done(&mut self) {
            self.requests.commits += 1;
            self.pending.extend(message(self.info, 2, &[]));
        }

        fn commit(&mut self, active: &[u32]) {
            for ext in self.requests.extensions.clone() {
                self.state(ext, active.contains(&ext));
            }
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
                        assert_eq!(version, [1, 2, 1, 7][global]);
                        *[
                            &mut self.list,
                            &mut self.info,
                            &mut self.manager,
                            &mut self.seat,
                        ][global] = new_id;
                    }
                    (id, 1) if id == self.info => {
                        let ext = word(&req, 3);
                        self.requests.extensions.push(ext);
                        assert!(self.handles.insert(ext, word(&req, 2)).is_none());
                    }
                    (id, 2) if id == self.manager => {
                        assert_eq!(word(&req, 3), self.seat);
                        let (&ext, _) = self
                            .handles
                            .iter()
                            .find(|(_, &proxy)| proxy == word(&req, 2))
                            .unwrap();
                        self.requests.activations.push(ext);
                    }
                    (id, 0) => {
                        self.requests.destroyed.push(id);
                        if id < TARGET {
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

    /// The script starts on the first sync after the capability probe.
    fn supported<T>(
        mut sync: impl FnMut(&mut Server) + Send,
        run: impl FnOnce(Connection) -> T,
    ) -> (T, Requests) {
        with_server(
            |server| match server.requests.syncs {
                1 => server.globals(VERSIONS),
                2 => server.enumerate(Some(2), "seat0"),
                _ => sync(server),
            },
            run,
        )
    }

    fn session(connection: Connection) -> Session {
        Session::open(target(), deadline(), |_| Ok(connection))
            .unwrap()
            .unwrap()
    }

    fn one_shot(connection: Connection) -> Result<bool> {
        let target = target();
        let req = Request {
            target: Some(target),
            ..Request::default()
        };
        activate(req, target.id, None, |_| Ok(connection))
    }

    fn assert_probe_only(requests: &Requests, syncs: usize) {
        assert_eq!(requests.syncs, syncs);
        assert!(requests.extensions.is_empty(), "{requests:?}");
        assert!(requests.activations.is_empty(), "{requests:?}");
    }

    fn assert_unsupported(script: impl FnMut(&mut Server) + Send + Copy, syncs: usize) {
        // A missing PID would be a hard refusal on a supported display.
        let target = Window { pid: 0, ..target() };
        let (available, requests) =
            with_server(script, |connection| probe_activation(|_| Ok(connection)));
        assert!(!available);
        assert_probe_only(&requests, syncs);
        let (activated, requests) = with_server(script, |connection| {
            activate(Request::default(), target.id, None, |_| Ok(connection))
        });
        assert!(!activated.unwrap());
        assert_probe_only(&requests, syncs);
        let (unsupported, requests) = with_server(script, |connection| {
            Session::open(target, deadline(), |_| Ok(connection))
                .unwrap()
                .is_none()
        });
        assert!(unsupported);
        assert_probe_only(&requests, syncs);
    }

    #[test]
    fn missing_globals_or_info_v1_stop_before_binding_extensions() {
        for versions in [
            [0, 3, 4, 9],
            [1, 0, 4, 9],
            [1, 1, 4, 9],
            [1, 3, 0, 9],
            [1, 3, 4, 0],
        ] {
            assert_unsupported(|server| server.globals(versions), 1);
        }
    }

    #[test]
    fn health_and_input_require_positive_capabilities_and_a_primary_seat() {
        for (capability, seat) in [(None, "seat0"), (Some(1), "seat0"), (Some(2), "Cua-Agent")] {
            assert_unsupported(
                |server| match server.requests.syncs {
                    1 => server.globals(VERSIONS),
                    2 => server.enumerate(capability, seat),
                    _ => panic!("unnecessary sync after denial"),
                },
                2,
            );
        }

        let (available, requests) = supported(
            |_| panic!("health probe requested extensions"),
            |connection| probe_activation(|_| Ok(connection)),
        );
        assert!(available);
        assert_probe_only(&requests, 2);
    }

    #[test]
    fn an_unregistered_window_never_opens_a_connection() {
        let target = Window {
            id: u64::MAX,
            pid: std::process::id(),
        };
        let connect = |_| panic!("window has no ext identifier");
        assert!(!activate(Request::default(), target.id, Some(target.pid), connect).unwrap());
        assert!(Session::open(target, deadline(), connect)
            .unwrap()
            .is_none());
    }

    #[test]
    fn only_a_verified_owner_can_request_an_extension() {
        let target = target();
        let unknown = ext_toplevel::test_register_identifier("cosmic-test-unverified");
        let other = Window {
            id: unknown,
            ..target
        };
        let wrong = Window {
            pid: target.pid + 1,
            ..target
        };
        for (id, pid, bound, reason) in [
            (target.id, None, None, "a target pid is required"),
            (target.id, Some(0), None, "a target pid is required"),
            (target.id, None, Some(other), "a target pid is required"),
            (unknown, Some(target.pid), None, "cannot verify"),
            (target.id, Some(wrong.pid), None, "belongs to pid"),
            (target.id, Some(target.pid), Some(wrong), "belongs to pid"),
        ] {
            let (err, requests) = supported(
                |_| unreachable!(),
                |connection| {
                    let req = Request {
                        target: bound,
                        ..Request::default()
                    };
                    activate(req, id, pid, |_| Ok(connection))
                        .unwrap_err()
                        .to_string()
                },
            );
            assert!(
                err.starts_with("foreground_unavailable:") && err.contains(reason),
                "{err}"
            );
            assert_probe_only(&requests, 2);
        }

        for unverified in [other, wrong, Window { pid: 0, ..target }] {
            let (err, requests) = supported(
                |_| unreachable!(),
                |connection| {
                    Session::open(unverified, deadline(), |_| Ok(connection))
                        .err()
                        .unwrap()
                },
            );
            assert!(err.to_string().starts_with("foreground_unavailable:"));
            assert_probe_only(&requests, 2);
        }
    }

    #[test]
    fn a_missing_identifier_gets_one_extra_round_trip_then_refuses() {
        let id = ext_toplevel::test_register_identifier("cosmic-test-gone");
        let pid = std::process::id();
        remember_listed_windows(&[window(id, Some(pid), "gone")], None);
        let (err, requests) = supported(
            |_| {},
            |connection| {
                activate(Request::default(), id, Some(pid), |_| Ok(connection)).unwrap_err()
            },
        );
        assert!(err
            .to_string()
            .contains(&format!("COSMIC no longer lists window {id}")));
        assert_probe_only(&requests, 3);
    }

    #[test]
    fn a_bound_request_supplies_the_owner_and_sends_get_and_activate_together() {
        let (activated, requests) = supported(
            |server| {
                assert_eq!(server.requests.syncs, 3);
                assert_eq!(server.requests.extensions, [TARGET]);
                assert_eq!(server.requests.activations, [TARGET]);
                server.commit(&[TARGET]);
            },
            one_shot,
        );
        assert!(activated.unwrap());
        assert_eq!(requests.syncs, 3);
    }

    #[test]
    fn direct_host_focus_does_not_need_save() {
        let (result, requests) = supported(
            |server| match server.requests.syncs {
                3 => server.commit(&[PRIOR]),
                4 => server.commit(&[TARGET]),
                _ => unreachable!(),
            },
            |connection| session(connection).focus(deadline()),
        );
        result.unwrap();
        assert_eq!(requests.activations, [TARGET]);
        assert_eq!(requests.extensions.len(), 3);
        assert_eq!(requests.extensions.last(), Some(&TARGET));
    }

    /// A dirty refresh is throttled, then info.done waits for the next
    /// quiet refresh. Only incoming syncs advance this compositor.
    fn throttled() -> impl FnMut(&mut Server) {
        let mut active = None;
        let mut refresh = None;
        let mut dirty = false;
        move |server| {
            let desired = server.requests.activations.last().copied().unwrap_or(PRIOR);
            if active != Some(desired) {
                active = Some(desired);
                refresh = Some(Instant::now());
                dirty = true;
            }
            if refresh.is_some_and(|at| at.elapsed() >= Duration::from_millis(150)) {
                if dirty {
                    for id in server.requests.extensions.clone() {
                        server.state(id, id == desired);
                    }
                    dirty = false;
                    refresh = Some(Instant::now());
                } else {
                    server.done();
                    refresh = None;
                }
            }
        }
    }

    #[test]
    fn one_shot_fits_both_refreshes_in_one_confirmation_budget() {
        let (result, requests) = supported(throttled(), one_shot);
        assert!(result.unwrap());
        assert_eq!(requests.extensions, [TARGET]);
        assert_eq!(requests.activations, [TARGET]);
        assert_eq!(requests.commits, 1);
    }

    #[test]
    fn session_can_save_focus_and_restore_across_throttled_batches() {
        let ((), requests) = supported(throttled(), |connection| {
            let mut session = session(connection);
            let prior = session.save(deadline()).unwrap().unwrap();
            assert_eq!(prior, Some(PRIOR));
            session.focus(deadline()).unwrap();
            session.restore(prior, deadline()).unwrap();
        });
        assert_eq!(requests.extensions.last(), Some(&TARGET));
        assert_eq!(requests.activations, [TARGET, PRIOR]);
        assert_eq!(requests.commits, 3);
    }

    #[test]
    fn an_early_done_cannot_complete_open_and_save_waits_out_a_partial_switch() {
        supported(
            |server| match server.requests.syncs {
                3 => {
                    server.state(PRIOR, true);
                    server.state(THIRD, false);
                    server.done();
                }
                4 => server.state(TARGET, false),
                5 => server.done(),
                6 => {
                    server.state(PRIOR, false);
                    server.state(TARGET, true);
                }
                7 => server.commit(&[PRIOR]),
                _ => unreachable!(),
            },
            |connection| {
                let mut session = session(connection);
                assert_eq!(
                    session.client.state.cosmic_handles[&TARGET].committed_state,
                    Some(false)
                );
                assert_eq!(session.save(deadline()).unwrap(), Some(Some(PRIOR)));
            },
        );
    }

    fn short_deadline() -> Instant {
        Instant::now() + Duration::from_millis(125)
    }

    #[test]
    fn transient_activation_reverted_before_done_never_confirms() {
        let (result, requests) = supported(
            |server| match server.requests.syncs {
                3 => server.state(TARGET, true),
                4 => server.commit(&[]),
                _ => {}
            },
            one_shot,
        );
        let error = result.unwrap_err().to_string();
        assert!(
            error.contains("COSMIC did not confirm activation") && error.contains("active: none"),
            "{error}"
        );
        assert_eq!(requests.commits, 1);
    }

    #[test]
    fn pending_deactivation_prevents_confirming_an_old_focused_baseline() {
        let (result, requests) = supported(
            |server| match server.requests.syncs {
                3 => server.commit(&[TARGET]),
                4 => server.state(TARGET, false),
                5 => server.commit(&[PRIOR]),
                6 => server.commit(&[TARGET]),
                _ => unreachable!(),
            },
            |connection| session(connection).focus(deadline()),
        );
        result.unwrap();
        assert_eq!(requests.activations, [TARGET]);
        assert_eq!(requests.syncs, 6);
    }

    fn never_quiet(server: &mut Server) {
        server.state(TARGET, true);
        server.string(TARGET, 2, &format!("frame {}", server.requests.syncs));
        server.ext_done(TARGET);
    }

    #[test]
    fn missing_cosmic_done_refuses_open_save_and_activation_even_with_ext_done() {
        let (err, requests) = supported(never_quiet, |connection| {
            Session::open(target(), short_deadline(), |_| Ok(connection))
                .err()
                .unwrap()
        });
        assert!(err
            .to_string()
            .contains("COSMIC did not commit toplevel state"));
        assert!(requests.activations.is_empty());
        let (err, requests) = supported(
            |server| {
                if server.requests.syncs == 3 {
                    server.commit(&[PRIOR]);
                } else {
                    never_quiet(server);
                }
            },
            |connection| session(connection).save(short_deadline()).unwrap_err(),
        );
        assert!(err
            .to_string()
            .contains("COSMIC did not commit toplevel state"));
        assert!(requests.activations.is_empty());
        let (result, requests) = supported(never_quiet, one_shot);
        let error = result.unwrap_err().to_string();
        assert!(
            error.contains("COSMIC did not commit toplevel state"),
            "{error}"
        );
        assert!(error.ends_with("no input was sent"));
        assert_eq!(requests.activations, [TARGET]);
    }

    #[test]
    fn ext_properties_remain_private_until_each_handle_done() {
        let ((), requests) = with_server(
            |server| match server.requests.syncs {
                1 => server.globals(VERSIONS),
                2 => {
                    server.capabilities(2);
                    server.toplevel(TARGET, IDENTIFIER);
                }
                3 | 5 => server.ext_done(TARGET),
                4 => {
                    server.string(TARGET, 2, "next");
                    server.string(TARGET, 3, "other");
                }
                _ => unreachable!(),
            },
            |connection| {
                let mut client = open_client(deadline(), |_| Ok(connection))
                    .unwrap()
                    .unwrap();
                assert!(client.state.toplevels.is_empty() && client.state.identifiers.is_empty());
                client.roundtrip(Some(deadline())).unwrap();
                assert_eq!(
                    client.state.ext_pid_for_identifier(IDENTIFIER),
                    Some(TARGET)
                );
                client.roundtrip(Some(deadline())).unwrap();
                assert_eq!(client.state.toplevels[&TARGET].title, "title");
                assert_eq!(client.state.toplevels[&TARGET].app_id, "app");
                client.roundtrip(Some(deadline())).unwrap();
                assert_eq!(client.state.toplevels[&TARGET].title, "next");
                assert_eq!(client.state.toplevels[&TARGET].app_id, "other");
                assert_eq!(
                    client.state.ext_pid_for_identifier(IDENTIFIER),
                    Some(TARGET)
                );
            },
        );
        assert_probe_only(&requests, 5);
    }

    #[test]
    fn a_late_ext_done_can_resolve_the_target_on_the_single_extra_sync() {
        let (result, requests) = with_server(
            |server| match server.requests.syncs {
                1 => server.globals(VERSIONS),
                2 => {
                    server.capabilities(2);
                    server.toplevel(TARGET, IDENTIFIER);
                }
                3 => {
                    assert!(server.requests.extensions.is_empty());
                    server.ext_done(TARGET);
                }
                4 => server.commit(&[TARGET]),
                _ => unreachable!(),
            },
            one_shot,
        );
        assert!(result.unwrap());
        assert_eq!(requests.syncs, 4);
        assert_eq!(requests.activations, [TARGET]);
    }

    #[test]
    fn target_close_refuses_immediately_and_discards_its_pending_activation() {
        let (result, requests) = supported(
            |server| {
                server.state(TARGET, true);
                server.close(TARGET);
            },
            one_shot,
        );
        let error = result.unwrap_err().to_string();
        assert!(
            error.contains("closed before activation was confirmed"),
            "{error}"
        );
        assert_eq!(requests.syncs, 3);
    }

    #[test]
    fn a_reused_ext_id_inherits_neither_identity_nor_activation() {
        let ((), requests) = supported(
            |server| match server.requests.syncs {
                3 => server.commit(&[TARGET]),
                4 => {
                    server.string(TARGET, 2, "stale pending title");
                    server.state(TARGET, true);
                    server.close(TARGET);
                }
                5 => {
                    assert_eq!(server.requests.destroyed, [server.handles[&TARGET], TARGET]);
                    server
                        .pending
                        .extend(message(server.list, 0, &TARGET.to_ne_bytes()));
                    server.string(TARGET, 4, "replacement");
                    server.ext_done(TARGET);
                    server.done();
                }
                _ => unreachable!(),
            },
            |connection| {
                let mut session = session(connection);
                let client = &mut session.client;
                assert!(client.state.toplevels[&TARGET].activated);
                let cosmic_id = client.state.cosmic_handles[&TARGET]
                    .proxy
                    .id()
                    .protocol_id();
                client.roundtrip(Some(deadline())).unwrap();
                let state = &client.state;
                assert!(state.toplevels[&TARGET].closed && !state.toplevels[&TARGET].activated);
                assert!(!state.ext_handles.contains_key(&TARGET));
                assert!(!state.cosmic_handles.contains_key(&TARGET));
                assert!(!state.cosmic_to_ext.contains_key(&cosmic_id));
                assert!(state.pending_cosmic_states.is_empty() && state.pending_ext.is_empty());
                assert!(state.ext_pid_for_identifier(IDENTIFIER).is_none());
                client.roundtrip(Some(deadline())).unwrap();
                let state = &client.state;
                assert_eq!(state.ext_pid_for_identifier("replacement"), Some(TARGET));
                assert_eq!(
                    state.toplevels[&TARGET],
                    LiveToplevel {
                        protocol_id: TARGET,
                        ..LiveToplevel::default()
                    }
                );
                assert!(session
                    .focus(deadline())
                    .unwrap_err()
                    .to_string()
                    .contains("closed"));
            },
        );
        assert!(requests.activations.is_empty());
    }

    #[test]
    fn save_does_not_guess_a_prior_or_reactivate_an_already_focused_target() {
        for (active, expected) in [
            (vec![PRIOR, THIRD], Some(None)),
            (vec![], Some(None)),
            (vec![TARGET], None),
        ] {
            let ((), requests) = supported(
                |server| {
                    if server.requests.syncs == 3 {
                        server.commit(&active);
                    }
                },
                |connection| {
                    let mut session = session(connection);
                    let prior = session.save(deadline()).unwrap();
                    assert_eq!(prior, expected);
                    if let Some(prior) = prior {
                        session.restore(prior, deadline()).unwrap();
                    }
                },
            );
            assert!(requests.activations.is_empty());
            assert_eq!(requests.syncs, 4);
        }
    }

    fn restore_after_focus(mut restore: impl FnMut(&mut Server) + Send) -> (Result<()>, Requests) {
        supported(
            |server| match server.requests.syncs {
                3 => server.commit(&[PRIOR]),
                4 => {}
                5 => server.commit(&[TARGET]),
                _ => restore(server),
            },
            |connection| {
                let mut session = session(connection);
                let prior = session.save(deadline()).unwrap().unwrap();
                assert_eq!(prior, Some(PRIOR));
                session.focus(deadline()).unwrap();
                session.restore(prior, short_deadline())
            },
        )
    }

    #[test]
    fn a_committed_or_pending_third_window_blocks_restore() {
        for committed in [true, false] {
            let (result, requests) = restore_after_focus(|server| {
                server.state(TARGET, false);
                server.state(THIRD, true);
                if committed {
                    server.done();
                }
            });
            result.unwrap();
            assert_eq!(requests.activations, [TARGET]);
            assert_eq!(requests.syncs, 6);
        }
    }

    #[test]
    fn restore_skips_a_closed_or_already_active_prior() {
        for closed in [true, false] {
            let (result, requests) = restore_after_focus(|server| {
                if closed {
                    server.close(PRIOR);
                } else {
                    server.commit(&[PRIOR]);
                }
            });
            result.unwrap();
            assert_eq!(requests.activations, [TARGET]);
        }
    }

    #[test]
    fn a_prior_closing_during_restore_is_successful_cleanup() {
        let (result, requests) = restore_after_focus(|server| {
            if server.requests.activations.last() == Some(&PRIOR) {
                server.close(PRIOR);
            }
        });
        result.unwrap();
        assert_eq!(requests.activations, [TARGET, PRIOR]);
        assert_eq!(requests.syncs, 7);
    }

    #[test]
    fn a_stalled_round_trip_names_cosmic_and_refuses_before_input() {
        let (err, _) = with_server(
            |server| server.stall = true,
            |connection| {
                Session::open(target(), short_deadline(), |_| Ok(connection))
                    .err()
                    .unwrap()
            },
        );
        assert_eq!(err.to_string(), "foreground_unavailable: COSMIC did not answer a Wayland round trip in time; no input was sent");

        let (err, requests) = supported(
            |server| {
                if server.requests.syncs == 3 {
                    server.commit(&[PRIOR]);
                } else {
                    server.stall = true;
                }
            },
            |connection| session(connection).focus(short_deadline()).unwrap_err(),
        );
        assert_eq!(err.to_string(), "foreground_unavailable: COSMIC did not answer a Wayland round trip in time; no input was sent");
        assert_eq!(requests.activations, [TARGET]);
    }

    #[test]
    fn restore_failures_never_claim_that_input_was_withheld() {
        for stall_at in [6, 7] {
            let (result, _) = restore_after_focus(|server| {
                server.stall = server.requests.syncs == stall_at;
            });
            assert_eq!(
                result.unwrap_err().to_string(),
                "COSMIC did not answer a Wayland round trip in time"
            );
        }

        for (withdraw_at, expected) in [(6, vec![TARGET]), (7, vec![TARGET, PRIOR])] {
            let (result, requests) = restore_after_focus(|server| {
                if server.requests.syncs == withdraw_at {
                    server.capabilities(1);
                    if withdraw_at == 7 {
                        server.commit(&[PRIOR]);
                    }
                }
            });
            assert_eq!(requests.activations, expected);
            assert_eq!(result.unwrap_err().to_string(), format!(
                "COSMIC's toplevel manager no longer advertises the activate capability for prior COSMIC toplevel {PRIOR}"
            ));
        }

        let (result, requests) = restore_after_focus(|_| {});
        assert_eq!(requests.activations, [TARGET, PRIOR]);
        assert_eq!(result.unwrap_err().to_string(), format!(
            "COSMIC did not confirm activation of prior COSMIC toplevel {PRIOR} (active: {TARGET} (title [app]))"
        ));
    }

    #[test]
    fn wire_arrays_ignore_incomplete_trailing_values() {
        let bytes = [2u32.to_ne_bytes(), 10u32.to_ne_bytes()].concat();
        assert_eq!(words(&bytes[..7]).collect::<Vec<_>>(), [2]);
        assert!(words(&bytes[..3]).next().is_none());
    }

    #[test]
    fn denied_routes_fall_through_to_a_single_wlroots_registry_probe() {
        use crate::routes::Backend;
        use crate::wayland::compositor::ask;
        use std::os::unix::net::UnixListener;

        if std::env::var_os("CUA_TEST_CHILD").is_some() {
            let window = Window { pid: 0, ..target() };
            let req = Request::default();
            assert!(Adapter.detect());
            assert!(!Adapter.activates_by_helper());
            assert!(matches!(Adapter.focus(req, window), Outcome::NotApplicable));
            let outcome = ask(&[Backend::Cosmic, Backend::Wlr], |adapter| {
                adapter.activate(req, window.id, None)
            });
            assert!(matches!(outcome, Outcome::NotApplicable));
            return;
        }

        // Give this process its own display and desktop classification.
        let runtime = tempfile::tempdir().unwrap();
        let path = runtime.path().join("wayland-7");
        let display = UnixListener::bind(&path).unwrap();
        let server = std::thread::spawn(move || {
            display
                .incoming()
                .map(|stream| {
                    Server::default().serve(stream.unwrap(), |server| match server.requests.syncs {
                        1 => server.globals(VERSIONS),
                        2 if server.manager != 0 => server.enumerate(Some(1), "seat0"),
                        _ => {}
                    })
                })
                .take_while(|requests| requests.syncs != 0)
                .collect::<Vec<_>>()
        });
        let test =
            "wayland::cosmic::tests::denied_routes_fall_through_to_a_single_wlroots_registry_probe";
        let mut child = crate::test_env::child(test, runtime.path());
        child
            .env("WAYLAND_DISPLAY", "wayland-7")
            .env("XDG_CURRENT_DESKTOP", "Other:COSMIC")
            .env(crate::wayland::ENABLE_WAYLAND_ENV, "1");
        crate::test_env::assert_passes(&mut child);
        // An empty connection ends the script after all actual probes.
        drop(UnixStream::connect(path).unwrap());
        let probes = server.join().unwrap();
        assert_eq!(probes.len(), 4);
        for (requests, expected) in probes.iter().zip([2, 2, 2, 1]) {
            assert_probe_only(requests, expected);
        }
    }

    #[test]
    fn committed_peer_focus_survives_a_late_initial_ext_done() {
        let (prior, _) = with_server(
            |server| match server.requests.syncs {
                1 => server.globals(VERSIONS),
                2 => {
                    server.capabilities(2);
                    server.toplevel(TARGET, IDENTIFIER);
                    server.ext_done(TARGET);
                    server.toplevel(PRIOR, "prior");
                }
                3 => assert!(server.requests.extensions.is_empty()),
                4 => server.commit(&[PRIOR]),
                5 => server.ext_done(PRIOR),
                _ => unreachable!(),
            },
            |connection| session(connection).save(deadline()).unwrap(),
        );
        assert_eq!(prior, Some(Some(PRIOR)));
    }

    #[test]
    fn restore_leaves_a_new_window_with_unknown_focus_alone() {
        let (result, requests) = restore_after_focus(|server| {
            server.toplevel(THIRD + 1, "new");
            server.ext_done(THIRD + 1);
        });
        result.unwrap();
        assert_eq!(requests.activations, [TARGET]);
    }

    #[test]
    fn a_stalled_health_probe_is_bounded_and_reports_no_support() {
        let start = Instant::now();
        let (supported, requests) = with_server(
            |server| {
                if server.requests.syncs == 1 {
                    server.globals(VERSIONS);
                } else {
                    server.stall = true;
                }
            },
            |connection| probe_activation(|_| Ok(connection)),
        );
        assert!(!supported);
        assert!(start.elapsed() < Duration::from_secs(2));
        assert_probe_only(&requests, 2);
    }

    #[test]
    fn a_synthetic_seat_named_during_late_enumeration_cannot_activate() {
        let (activated, requests) = with_server(
            |server| match server.requests.syncs {
                1 => server.globals(VERSIONS),
                2 => {
                    server.capabilities(2);
                    server.toplevel(TARGET, IDENTIFIER);
                }
                3 => {
                    server.string(server.seat, 1, "Cua-Agent");
                    server.ext_done(TARGET);
                }
                _ => unreachable!(),
            },
            one_shot,
        );
        assert!(!activated.unwrap());
        assert_probe_only(&requests, 3);
    }

    #[test]
    fn duplicate_ext_identifiers_never_pick_an_arbitrary_handle() {
        let (result, requests) = with_server(
            |server| match server.requests.syncs {
                1 => server.globals(VERSIONS),
                2 => {
                    server.capabilities(2);
                    for id in [TARGET, PRIOR] {
                        server.toplevel(id, IDENTIFIER);
                        server.ext_done(id);
                    }
                }
                3 => {}
                _ => unreachable!(),
            },
            one_shot,
        );
        assert!(result
            .unwrap_err()
            .to_string()
            .starts_with("foreground_unavailable:"));
        assert_probe_only(&requests, 3);
    }
}
