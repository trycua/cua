// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Local Hyprland input after the common Driver registry admits the action.
//! Production v3 uses per-action target binding, not a second approval system.
//! Protocol 0 remains an explicitly selected, nonshipping test experiment.

use std::collections::HashMap;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, TryLockError};
use std::time::{Duration, Instant};

use super::hyprland_compatibility::Admission;
use crate::interaction::operation_deadline;
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};

const TIMEOUT: Duration = Duration::from_secs(3);
const CANCELLATION_POLL: Duration = Duration::from_millis(25);
/// Gap between acknowledged `type_text` characters. The plugin's
/// acknowledgement says the compositor delivered the key, not that the client
/// read it, and Wayland gives a compositor no fence on a client's event
/// processing. Measured in #3901 on Hyprland 0.56.2: 10 ms dropped keys from a
/// native GTK burst, 25 ms passed `type_text("abc")`, Return, save and
/// document read-back.
const TEXT_ACTION_GAP: Duration = Duration::from_millis(25);
/// A lane's agent seat is advertised only from `CLAIM` until the lane goes
/// idle, so a target may bind it a moment after selection. While the plugin
/// reports `bound: false`, select the target again for at most this long;
/// a target that never binds then refuses `client_not_bound` as before.
const SEAT_BIND_WAIT: Duration = Duration::from_secs(1);
const SEAT_BIND_POLL: Duration = Duration::from_millis(25);
const MAX_PACKET: usize = 2048;
const MAX_LANES: usize = 2;

#[derive(Clone, Copy, PartialEq, Eq)]
enum DeliveryRoute {
    Background,
    Foreground,
}

impl DeliveryRoute {
    fn mode(self) -> &'static str {
        match self {
            Self::Background => "background",
            Self::Foreground => "foreground",
        }
    }

    fn acknowledgement(self) -> &'static str {
        match self {
            Self::Background => "synthetic_events",
            Self::Foreground => "primary_foreground",
        }
    }
}

fn validate_target_route(target: &Value, route: DeliveryRoute) -> Result<()> {
    if route == DeliveryRoute::Foreground {
        ensure!(
            target["route"] == "primary_foreground",
            "foreground target route mismatch"
        );
    }
    Ok(())
}

/// Validate the whole string before dispatching any keys. Physical key delivery
/// uses the compositor's keyboard layout; these codes describe US ASCII keys.
pub(crate) fn text_actions(text: &str) -> Result<Vec<Action>> {
    let text = super::text_keys::typable_text(text)?;
    if text.len() > 4096 || !text.is_ascii() {
        return Err(super::text_keys::refused(
            "Hyprland text takes at most 4096 ASCII bytes",
        ));
    }
    text.bytes()
        .map(|byte| {
            let (keycode, shift) = match byte {
                b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' => (
                    super::key_to_evdev(&(byte as char).to_string())
                        .context("unsupported text key")?,
                    byte.is_ascii_uppercase(),
                ),
                b' ' => (57, false),
                b'\t' => (15, false),
                b'\n' => (28, false),
                b'-' => (12, false),
                b'_' => (12, true),
                b'=' => (13, false),
                b'+' => (13, true),
                b'[' => (26, false),
                b'{' => (26, true),
                b']' => (27, false),
                b'}' => (27, true),
                b';' => (39, false),
                b':' => (39, true),
                b'\'' => (40, false),
                b'"' => (40, true),
                b'`' => (41, false),
                b'~' => (41, true),
                b'\\' => (43, false),
                b'|' => (43, true),
                b',' => (51, false),
                b'<' => (51, true),
                b'.' => (52, false),
                b'>' => (52, true),
                b'/' => (53, false),
                b'?' => (53, true),
                b'!' => (2, true),
                b'@' => (3, true),
                b'#' => (4, true),
                b'$' => (5, true),
                b'%' => (6, true),
                b'^' => (7, true),
                b'&' => (8, true),
                b'*' => (9, true),
                b'(' => (10, true),
                b')' => (11, true),
                other => {
                    return Err(super::text_keys::refused(format!(
                        "Hyprland text has no key for {:?}",
                        char::from(other)
                    )))
                }
            };
            Ok(Action::TextKey { keycode, shift })
        })
        .collect()
}

/// Wheel detents per `by: "page"` unit. This is the same documented
/// approximation the Windows foreground fallback uses (page = 3 detents); it is
/// not a toolkit-measured viewport fraction, and callers must not treat a page
/// as an exact viewport.
pub(crate) const PAGE_WHEEL_DETENTS: usize = 3;
/// Public scroll `amount` bound (before the page multiplier).
const MAX_SCROLL_AMOUNT: usize = 50;
/// One protocol packet carries at most 100 detents (|value| <= 1000 at 10 per
/// detent). Larger requests are decomposed, never clamped.
const MAX_DETENTS_PER_PACKET: usize = 100;

/// Validate the whole request before dispatching anything, then expand it to
/// wheel packets. `amount` is the public 1..=50 count of lines or pages. A page
/// request that exceeds one packet becomes several consecutive same-direction
/// packets whose detents sum exactly to `amount * PAGE_WHEEL_DETENTS`.
pub(crate) fn scroll_actions(
    point: Option<(f64, f64)>,
    direction: &str,
    amount: usize,
    by: cua_driver_contract::ScrollBy,
) -> Result<Vec<Action>> {
    ensure!(
        (1..=MAX_SCROLL_AMOUNT).contains(&amount),
        "unsupported scroll amount"
    );
    ensure!(
        matches!(direction, "up" | "down" | "left" | "right"),
        "unsupported scroll direction"
    );
    let mut remaining = match by {
        cua_driver_contract::ScrollBy::Line => amount,
        cua_driver_contract::ScrollBy::Page => amount * PAGE_WHEEL_DETENTS,
    };
    let mut actions = Vec::new();
    while remaining > 0 {
        let chunk = remaining.min(MAX_DETENTS_PER_PACKET);
        actions.push(Action::Scroll {
            point,
            direction: direction.to_owned(),
            amount: chunk,
        });
        remaining -= chunk;
    }
    Ok(actions)
}

/// Cancellation belongs to one invocation, never to its session's next call.
#[derive(Clone, Default)]
pub(crate) struct ActionCancellation(Arc<AtomicBool>);

pub(crate) struct CancelOnDrop(ActionCancellation);

impl ActionCancellation {
    pub(crate) fn invocation() -> (CancelOnDrop, Self) {
        let cancellation = Self::default();
        (CancelOnDrop(cancellation.clone()), cancellation)
    }

    fn check(&self) -> Result<()> {
        if self.0.load(Ordering::Acquire) {
            return Err(ActionCancelled.into());
        }
        Ok(())
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0 .0.store(true, Ordering::Release);
    }
}

#[derive(Debug)]
pub(crate) struct ActionCancelled;

impl std::fmt::Display for ActionCancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Hyprland input invocation cancelled")
    }
}

impl std::error::Error for ActionCancelled {}

/// Both reservations are explicitly occupied; no target or action was sent.
#[derive(Debug)]
pub(crate) struct LaneBusy;

impl std::fmt::Display for LaneBusy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("both isolated input lanes are in use; end an owning session first")
    }
}

impl std::error::Error for LaneBusy {}

/// A sent action has no trustworthy final reply. The count describes only
/// acknowledged gesture phases (drag start, completed text keys, or completed
/// wheel packets of a multi-packet scroll), never a
/// total event count or proof that no later events landed.
#[derive(Debug)]
pub struct DispatchUnknown {
    pub acknowledged_phases: u32,
    detail: String,
}

impl std::fmt::Display for DispatchUnknown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}; final input delivery is unknown", self.detail)
    }
}

impl std::error::Error for DispatchUnknown {}

/// The plugin's fixed failure detail and availability predicate for an
/// uncertain foreground reply. Only plain identifiers are carried; the
/// outcome stays unknown and is never retried.
fn partial_unknown_cause(reply: &Value) -> String {
    let identifier = |field: &str| {
        reply[field]
            .as_str()
            .filter(|text| {
                !text.is_empty()
                    && text.len() <= 64
                    && text.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
            })
            .map(str::to_owned)
    };
    match (identifier("detail"), identifier("unavailable")) {
        (Some(detail), Some(unavailable)) => format!(" ({detail}; unavailable: {unavailable})"),
        (Some(detail), None) => format!(" ({detail})"),
        (None, Some(unavailable)) => format!(" (unavailable: {unavailable})"),
        (None, None) => String::new(),
    }
}

pub(crate) fn unknown_dispatch(error: anyhow::Error, acknowledged_phases: u32) -> anyhow::Error {
    DispatchUnknown {
        acknowledged_phases,
        detail: error.to_string(),
    }
    .into()
}

pub fn enabled() -> bool {
    super::is_wayland()
        && super::hyprland::is_session()
        && (protocol() == InputProtocol::Experiment
            || (0..MAX_LANES).any(|lane| {
                socket_path(lane).ok().is_some_and(|path| {
                    std::fs::symlink_metadata(path)
                        .ok()
                        .is_some_and(|metadata| {
                            metadata.file_type().is_socket()
                                && metadata.uid() == unsafe { libc::geteuid() }
                        })
                })
            }))
}

/// Whether background (isolated seat) input can reach window `address` of
/// `pid`, the check a background session makes when it opens. `Err` carries
/// the refusal reason (`client_xwayland`, ...). Per-action checks, such as a
/// toolkit that drops background keys, still apply to each action. Only
/// meaningful while [`enabled`].
pub fn background_admission(pid: u32, address: u64) -> std::result::Result<(), &'static str> {
    if protocol() == InputProtocol::Production {
        super::hyprland_compatibility::admit(pid, address, false).map(|_| ())
    } else {
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InputProtocol {
    Production,
    Experiment,
}

fn protocol() -> InputProtocol {
    if std::env::var("CUA_DRIVER_EXPERIMENTAL_HYPRLAND_INPUT").as_deref() == Ok("1") {
        InputProtocol::Experiment
    } else {
        InputProtocol::Production
    }
}

impl InputProtocol {
    fn version(self) -> u64 {
        match self {
            Self::Production => 3,
            Self::Experiment => 0,
        }
    }

    fn socket_name(self, lane: usize) -> Result<&'static str> {
        Ok(match (self, lane) {
            (Self::Production, 0) => "cua-input-v3.sock",
            (Self::Production, 1) => "cua-input-v3-2.sock",
            (Self::Experiment, 0) => "cua-input-test.sock",
            (Self::Experiment, 1) => "cua-input-test-2.sock",
            _ => bail!("invalid isolated input lane"),
        })
    }
}

/// Coordinates are window-local logical units. Hyprland's existing capture()
/// normalizes physical buffers to logical dimensions; tool routes undo only
/// the later preview resize (or zoom), so no additional scale division belongs
/// here. TARGET bounds and revision remain authoritative at dispatch.
pub enum Action {
    Activate,
    TextKey {
        keycode: u32,
        shift: bool,
    },
    Click {
        x: f64,
        y: f64,
        button: u32,
        count: usize,
    },
    Key {
        key: String,
        modifiers: Vec<String>,
    },
    Scroll {
        point: Option<(f64, f64)>,
        direction: String,
        amount: usize,
    },
    Drag {
        from: (f64, f64),
        to: (f64, f64),
        duration_ms: u64,
    },
    /// Pointer enter and motion on the lane's agent seat, no button. The lane
    /// keeps passive pointer focus there, so hover state persists. Background
    /// only, and only when the plugin's HELLO advertises `hover`.
    Hover {
        x: f64,
        y: f64,
    },
}

/// The refusal for a hover the connected plugin cannot perform. Plugins built
/// before `HOVER` existed omit `hover` from HELLO; nothing is sent.
pub(crate) const HOVER_UNSUPPORTED: &str = "hover_unsupported";

struct Client {
    socket: socket2::Socket,
    cancellation: ActionCancellation,
    protocol: InputProtocol,
    foreground_supported: bool,
    hover_supported: bool,
    delivery_route: Option<DeliveryRoute>,
    // Assigned by the compositor to this connection, never by the local pool.
    lane: Option<usize>,
    owner: String,
    path: PathBuf,
    pid: u32,
    address: u64,
    epoch: String,
    challenge: String,
    sequence: u64,
}

fn socket_path(lane: usize) -> Result<PathBuf> {
    let runtime =
        PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").context("missing XDG_RUNTIME_DIR")?);
    let signature =
        std::env::var("HYPRLAND_INSTANCE_SIGNATURE").context("missing Hyprland instance")?;
    ensure!(runtime.is_absolute(), "XDG_RUNTIME_DIR must be absolute");
    ensure!(
        !signature.is_empty()
            && signature
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
            && signature != "."
            && signature != "..",
        "invalid Hyprland instance"
    );
    Ok(runtime
        .join("hypr")
        .join(signature)
        .join(protocol().socket_name(lane)?))
}

fn hex_field(value: &Value, name: &str) -> Result<String> {
    let field = value[name].as_str().context("missing protocol hex field")?;
    ensure!(
        field.len() == 32
            && field
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "invalid {name}"
    );
    Ok(field.to_owned())
}

fn validate_reply(value: &Value) -> Result<()> {
    match value["ok"].as_bool() {
        Some(true) => Ok(()),
        Some(false) => {
            ensure!(
                value["code"].as_str().is_some() && value["detail"].as_str().is_some(),
                "malformed refusal"
            );
            Ok(())
        }
        None => bail!("missing protocol result"),
    }
}

fn wait(
    socket: &socket2::Socket,
    owner: &str,
    cancellation: &ActionCancellation,
    events: i16,
    deadline: Instant,
) -> Result<()> {
    loop {
        cancellation.check()?;
        ensure!(
            !cua_driver_core::session::is_session_ending(owner),
            "Hyprland input session ending; dispatch effect is unknown"
        );
        let remaining = deadline.saturating_duration_since(Instant::now());
        ensure!(
            !remaining.is_zero(),
            "Hyprland input timeout; dispatch effect is unknown"
        );
        let mut fd = libc::pollfd {
            fd: socket.as_raw_fd(),
            events,
            revents: 0,
        };
        let interval = remaining.min(CANCELLATION_POLL);
        let result = unsafe { libc::poll(&mut fd, 1, interval.as_millis().max(1) as i32) };
        if result < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error.into());
        }
        if result == 0 {
            continue;
        }
        cancellation.check()?;
        ensure!(
            !cua_driver_core::session::is_session_ending(owner),
            "Hyprland input session ending; dispatch effect is unknown"
        );
        ensure!(
            fd.revents & (libc::POLLERR | libc::POLLNVAL) == 0,
            "Hyprland input connection failed"
        );
        ensure!(fd.revents & events != 0, "Hyprland input disconnected");
        return Ok(());
    }
}

impl Client {
    fn peer_closed(&self) -> bool {
        let mut fd = libc::pollfd {
            fd: self.socket.as_raw_fd(),
            events: libc::POLLRDHUP,
            revents: 0,
        };
        // A zero-length SEQPACKET is valid, so recv/peek returning zero is
        // not proof of EOF. Poll only for hangup, without reading any queued
        // replies or waiting while the pool mutex is held. Uncertain results
        // (including an interrupted poll) keep the existing reservation.
        let result = unsafe { libc::poll(&mut fd, 1, 0) };
        result > 0 && fd.revents & (libc::POLLHUP | libc::POLLRDHUP) != 0
    }

    fn attest(&self) -> Result<()> {
        let wayland = super::hyprland::wayland_connection()?;
        super::hyprland::verify_capture_peer(&wayland)?;
        ensure!(
            super::compositor_peer::peer_pid(self.socket.as_raw_fd())?
                == super::compositor_peer::peer_pid(wayland.backend().poll_fd().as_raw_fd())?,
            "input plugin and Wayland name different compositor processes"
        );
        Ok(())
    }

    fn connect(
        path: PathBuf,
        owner: String,
        pid: u32,
        address: u64,
        lane: usize,
        cancellation: ActionCancellation,
    ) -> Result<Option<Self>> {
        cancellation.check()?;
        let socket = socket2::Socket::new(
            socket2::Domain::UNIX,
            socket2::Type::from(libc::SOCK_SEQPACKET),
            None,
        )?;
        socket.connect_timeout(&socket2::SockAddr::unix(&path)?, TIMEOUT)?;
        socket.set_nonblocking(true)?;
        let mut client = Self {
            socket,
            cancellation,
            protocol: protocol(),
            foreground_supported: false,
            hover_supported: false,
            delivery_route: None,
            lane: None,
            owner,
            path,
            pid,
            address,
            epoch: String::new(),
            challenge: String::new(),
            sequence: 0,
        };
        if client.attest_and_handshake(lane, Self::attest)? {
            Ok(Some(client))
        } else {
            Ok(None)
        }
    }

    fn attest_and_handshake(
        &mut self,
        lane: usize,
        attest: impl FnOnce(&Self) -> Result<()>,
    ) -> Result<bool> {
        attest(self)?;
        self.handshake(lane)
    }

    /// Only an explicit busy reservation permits another endpoint attempt.
    /// Malformed replies and connection errors have unknown outcomes.
    fn handshake(&mut self, expected_lane: usize) -> Result<bool> {
        ensure!(expected_lane < MAX_LANES, "invalid isolated input lane");
        let hello = self.request("HELLO")?;
        ensure!(
            hello["ok"] == true && hello["protocol"].as_u64() == Some(self.protocol.version()),
            "isolated input protocol mismatch; no downgrade is permitted"
        );
        self.epoch = hex_field(&hello, "epoch")?;
        self.foreground_supported =
            self.protocol == InputProtocol::Production && hello["foreground_target"] == true;
        self.hover_supported = self.protocol == InputProtocol::Production && hello["hover"] == true;
        if self.protocol == InputProtocol::Experiment {
            self.challenge = hex_field(&hello, "challenge")?;
        } else {
            ensure!(
                hello.get("challenge").is_none(),
                "production input unexpectedly requires a signer"
            );
        }
        let claim = self.request("CLAIM")?;
        if claim["ok"] == false {
            if claim["code"] == "lane_busy" && claim["detail"] == "lane_busy" {
                return Ok(false);
            }
            bail!("isolated input lane claim refused: {claim}");
        }
        ensure!(
            claim["lane"].as_u64() == Some(expected_lane as u64),
            "invalid isolated input lane claim"
        );
        self.lane = Some(expected_lane);
        Ok(true)
    }

    fn request(&self, packet: &str) -> Result<Value> {
        let deadline = operation_deadline(TIMEOUT);
        self.send_packet(packet, deadline)?;
        self.receive(deadline)
    }

    fn send_packet(&self, packet: &str, deadline: Instant) -> Result<()> {
        ensure!(
            packet.len() <= MAX_PACKET && packet.is_ascii(),
            "invalid input packet"
        );
        loop {
            wait(
                &self.socket,
                &self.owner,
                &self.cancellation,
                libc::POLLOUT,
                deadline,
            )?;
            let count = unsafe {
                libc::send(
                    self.socket.as_raw_fd(),
                    packet.as_ptr().cast(),
                    packet.len(),
                    libc::MSG_NOSIGNAL,
                )
            };
            if count < 0 {
                let error = std::io::Error::last_os_error();
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                ) {
                    continue;
                }
                return Err(error.into());
            }
            ensure!(count as usize == packet.len(), "partial input packet");
            break;
        }
        Ok(())
    }

    fn receive(&self, deadline: Instant) -> Result<Value> {
        let mut bytes = [0u8; MAX_PACKET];
        loop {
            wait(
                &self.socket,
                &self.owner,
                &self.cancellation,
                libc::POLLIN,
                deadline,
            )?;
            let count = unsafe {
                libc::recv(
                    self.socket.as_raw_fd(),
                    bytes.as_mut_ptr().cast(),
                    bytes.len(),
                    libc::MSG_TRUNC,
                )
            };
            if count < 0 {
                let error = std::io::Error::last_os_error();
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                ) {
                    continue;
                }
                return Err(error.into());
            }
            ensure!(
                count > 0 && count as usize <= MAX_PACKET,
                "closed or oversized input reply"
            );
            let value: Value = serde_json::from_slice(&bytes[..count as usize])?;
            validate_reply(&value)?;
            return Ok(value);
        }
    }

    fn execute_routed_with_attest(
        &mut self,
        action: Action,
        started: Option<tokio::sync::oneshot::Sender<()>>,
        route: DeliveryRoute,
        attest: fn(&Self) -> Result<()>,
    ) -> Result<Value> {
        self.cancellation.check()?;
        ensure!(self.lane.is_some(), "isolated input lane is not claimed");
        self.check_route(route)?;
        ensure!(
            route == DeliveryRoute::Foreground || !matches!(&action, Action::Activate),
            "action requires foreground input"
        );
        ensure!(
            route == DeliveryRoute::Background || !matches!(&action, Action::Hover { .. }),
            "hover is background input only"
        );
        if matches!(&action, Action::Hover { .. }) && !self.hover_supported {
            return Ok(json!({"ok":false,"code":HOVER_UNSUPPORTED,"detail":HOVER_UNSUPPORTED}));
        }
        ensure!(
            self.delivery_route.is_none_or(|bound| bound == route),
            "input route is immutable"
        );
        self.delivery_route = Some(route);
        let is_drag = matches!(&action, Action::Drag { .. });
        let mut started = started;
        // Foreground's attestation covers the whole logical call. Background
        // attests here because it has no call-level attestation.
        if route == DeliveryRoute::Background {
            attest(self)?;
        }
        let target = self.bind_target_after_seat(&action, route)?;
        if target["ok"] == false {
            return Ok(target);
        }
        let token = hex_field(&target, "target")?;
        let revision = target["revision"]
            .as_u64()
            .context("missing target revision")?;
        let width = target["width"].as_f64().context("missing target width")?;
        let height = target["height"].as_f64().context("missing target height")?;
        ensure!(
            width.is_finite() && height.is_finite() && width > 0.0 && height > 0.0,
            "invalid target geometry"
        );
        self.sequence = self.sequence.checked_add(1).context("sequence exhausted")?;
        let packet = action.packet(self.sequence, &token, revision, width, height)?;
        let mut reply = self.dispatch_routed_with_started(&packet, is_drag, &mut started, route)?;
        if reply["ok"] == false && self.protocol == InputProtocol::Experiment {
            // Never report a pending operator grant as successful dispatch.
            reply["epoch"] = json!(self.epoch);
            reply["challenge"] = json!(self.challenge);
            reply["target"] = json!(token);
            reply["revision"] = json!(revision);
        }
        Ok(reply)
    }

    fn dispatch_routed_with_started(
        &self,
        packet: &str,
        is_drag: bool,
        started: &mut Option<tokio::sync::oneshot::Sender<()>>,
        route: DeliveryRoute,
    ) -> Result<Value> {
        let deadline = operation_deadline(TIMEOUT);
        self.send_packet(packet, deadline).map_err(|error| {
            // Cancellation here precedes sending the action. Once sent, even
            // cancellation while waiting for its first reply is indeterminate.
            if error.is::<ActionCancelled>() {
                error
            } else {
                unknown_dispatch(error, 0)
            }
        })?;
        let mut reply = self
            .receive(deadline)
            .map_err(|error| unknown_dispatch(error, 0))?;
        let acknowledged = reply["ok"] == true && reply["phase"] == "started";
        if acknowledged {
            if !is_drag {
                return Err(unknown_dispatch(
                    anyhow::anyhow!("unexpected input start acknowledgement"),
                    0,
                ));
            }
            if let Some(started) = started.take() {
                let _ = started.send(());
            }
            reply = self
                .receive(operation_deadline(TIMEOUT))
                .map_err(|error| unknown_dispatch(error, 1))?;
        }
        if route == DeliveryRoute::Foreground
            && reply["ok"] == false
            && reply["code"] == "foreground_partial_unknown"
        {
            return Err(unknown_dispatch(
                anyhow::anyhow!(
                    "foreground activation or input may have started{}",
                    partial_unknown_cause(&reply)
                ),
                u32::from(acknowledged),
            ));
        }
        if reply["ok"] == true {
            if reply["effect"] != "unverifiable" || reply["route"] != route.acknowledgement() {
                return Err(unknown_dispatch(
                    anyhow::anyhow!("invalid action acknowledgement"),
                    u32::from(acknowledged),
                ));
            }
        } else if acknowledged {
            reply["effect"] = json!("partial");
            reply["delivery"] = json!({"mode":route.mode(),"delivered_count":1});
        }
        Ok(reply)
    }

    fn check_route(&self, route: DeliveryRoute) -> Result<()> {
        ensure!(
            route == DeliveryRoute::Background
                || (self.protocol == InputProtocol::Production && self.foreground_supported),
            "Hyprland foreground input is unavailable; no fallback or downgrade is permitted"
        );
        Ok(())
    }

    fn bind_target(&self, action: &Action, route: DeliveryRoute) -> Result<Value> {
        self.check_route(route)?;
        let target = self.request(&self.target_packet_routed(action, route))?;
        if target["ok"] == true {
            validate_target_route(&target, route)?;
        }
        Ok(target)
    }

    /// Background selection waits, bounded, for the target to bind the lane's
    /// newly advertised seat. Each poll is a fresh selection that retires the
    /// previous unused grant, and no action is sent until it returns; plugins
    /// that omit `bound` never wait.
    fn bind_target_after_seat(&self, action: &Action, route: DeliveryRoute) -> Result<Value> {
        let deadline = operation_deadline(SEAT_BIND_WAIT);
        loop {
            let target = self.bind_target(action, route)?;
            if route != DeliveryRoute::Background
                || target["ok"] != true
                || target["bound"] != false
                || Instant::now() >= deadline
            {
                return Ok(target);
            }
            self.cancellation.check()?;
            std::thread::sleep(
                SEAT_BIND_POLL.min(deadline.saturating_duration_since(Instant::now())),
            );
        }
    }

    fn target_packet_routed(&self, action: &Action, route: DeliveryRoute) -> String {
        let command = match route {
            DeliveryRoute::Background => "TARGET",
            DeliveryRoute::Foreground => "FOREGROUND_TARGET",
        };
        let target = format!("{command} {} {:x}", self.pid, self.address);
        if self.protocol == InputProtocol::Production {
            format!("{target} {}", action.capability())
        } else {
            target
        }
    }
}

impl Action {
    fn capability(&self) -> u8 {
        match self {
            Self::Activate => 16,
            Self::Click { .. } => 1,
            Self::Key { .. } | Self::TextKey { .. } => 2,
            Self::Scroll { .. } => 4,
            Self::Drag { .. } => 8,
            Self::Hover { .. } => 32,
        }
    }

    fn packet(
        &self,
        sequence: u64,
        token: &str,
        revision: u64,
        width: f64,
        height: f64,
    ) -> Result<String> {
        let point = |x: f64, y: f64| -> Result<()> {
            ensure!(
                x.is_finite() && y.is_finite() && x >= 0.0 && y >= 0.0 && x < width && y < height,
                "input point outside attested logical target geometry"
            );
            Ok(())
        };
        let prefix = format!("{sequence} {token} {revision}");
        Ok(match self {
            Self::Activate => format!("ACTIVATE {prefix}"),
            Self::TextKey { keycode, shift } => {
                ensure!((1..=57).contains(keycode), "unsupported text key");
                format!("KEY {prefix} {keycode} {}", u8::from(*shift))
            }
            Self::Click {
                x,
                y,
                button,
                count,
            } => {
                point(*x, *y)?;
                ensure!(
                    (1..=2).contains(count),
                    "isolated input supports only single or double clicks"
                );
                let button = match *button {
                    1 => 272,
                    2 => 274,
                    3 => 273,
                    _ => bail!("unsupported click button"),
                };
                format!("CLICK {prefix} {x} {y} {button} {count}")
            }
            Self::Key { key, modifiers } => {
                let keycode = super::key_to_evdev(key)
                    .context("key has no evdev mapping; Unicode text is unsupported")?;
                let mut mask = 0;
                for modifier in modifiers {
                    mask |= match modifier.to_ascii_lowercase().as_str() {
                        "shift" => 1,
                        "ctrl" | "control" => 2,
                        "alt" | "option" => 4,
                        "super" | "meta" | "cmd" | "command" | "win" => 8,
                        _ => bail!("unsupported modifier"),
                    };
                }
                format!("KEY {prefix} {keycode} {mask}")
            }
            Self::Scroll {
                point: position,
                direction,
                amount,
            } => {
                let (x, y) = (*position).unwrap_or((width / 2.0, height / 2.0));
                point(x, y)?;
                ensure!((1..=100).contains(amount), "unsupported scroll amount");
                let (axis, sign) = match direction.as_str() {
                    "up" => (0, -1),
                    "down" => (0, 1),
                    "left" => (1, -1),
                    "right" => (1, 1),
                    _ => bail!("unsupported scroll direction"),
                };
                let value = *amount as i32 * 10 * sign;
                format!("SCROLL {prefix} {x} {y} {axis} {value}")
            }
            Self::Drag {
                from: (x1, y1),
                to: (x2, y2),
                duration_ms,
            } => {
                point(*x1, *y1)?;
                point(*x2, *y2)?;
                ensure!(
                    (50..=2000).contains(duration_ms),
                    "isolated drag duration must be 50–2000 ms"
                );
                format!("DRAG {prefix} {x1} {y1} {x2} {y2} {duration_ms}")
            }
            Self::Hover { x, y } => {
                point(*x, *y)?;
                format!("HOVER {prefix} {x} {y}")
            }
        })
    }
}

struct SessionClient {
    client: Mutex<Option<Client>>,
}

impl SessionClient {
    fn lock(&self, cancellation: &ActionCancellation) -> Result<MutexGuard<'_, Option<Client>>> {
        loop {
            cancellation.check()?;
            match self.client.try_lock() {
                Ok(mut slot) => {
                    // Cancellation may race with the previous owner releasing.
                    // Refuse before touching its connection or sending packets.
                    cancellation.check()?;
                    // The compositor can expire an idle connection while its
                    // owner remains active. Reconnect before any new dispatch,
                    // keeping queued callers on this same serialization mutex.
                    if slot.as_ref().is_some_and(Client::peer_closed) {
                        *slot = None;
                    }
                    return Ok(slot);
                }
                Err(TryLockError::WouldBlock) => {
                    crate::input::action::admit(|| ())?;
                    crate::interaction::pause(CANCELLATION_POLL);
                }
                Err(TryLockError::Poisoned(_)) => bail!("input connection poisoned"),
            }
        }
    }
}

/// The compositor owns the cross-process allocation. No target or action has
/// been sent while this bounded search is running, and errors never fall back.
fn claim_available(mut connect: impl FnMut(usize) -> Result<Option<Client>>) -> Result<Client> {
    for lane in 0..MAX_LANES {
        if let Some(client) = connect(lane)? {
            return Ok(client);
        }
    }
    Err(LaneBusy.into())
}

static CLIENTS: OnceLock<Mutex<HashMap<String, Arc<SessionClient>>>> = OnceLock::new();

fn clients() -> &'static Mutex<HashMap<String, Arc<SessionClient>>> {
    CLIENTS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The registry supplies a runtime-private lifecycle identity. Public labels
/// are already namespaced there; labels never grant input authority here.
fn session_client(owner: &str) -> Result<Arc<SessionClient>> {
    ensure!(
        !owner.is_empty() && owner != "default",
        "authenticated lifecycle required"
    );
    let mut clients = clients()
        .lock()
        .map_err(|_| anyhow::anyhow!("input pool poisoned"))?;
    if let Some(client) = clients.get(owner) {
        return Ok(client.clone());
    }
    // Failed claims leave empty slots; the compositor may also close idle
    // connections without their owning sessions making another call.
    // Reclaim only idle entries: queued callers must keep the same mutex.
    // Never wait for a per-session mutex while holding the pool lock.
    clients.retain(|_, client| {
        Arc::strong_count(client) > 1
            || client.client.try_lock().map_or(true, |slot| {
                slot.as_ref().is_some_and(|client| !client.peer_closed())
            })
    });
    if clients.len() >= MAX_LANES {
        return Err(LaneBusy.into());
    }
    let client = Arc::new(SessionClient {
        client: Mutex::new(None),
    });
    clients.insert(owner.to_owned(), client.clone());
    Ok(client)
}

pub fn cleanup_session(owner: &str) {
    let client = clients().lock().unwrap().get(owner).cloned();
    if let Some(client) = client {
        // In-flight waits observe the common termination signal and drop
        // their owned socket promptly. Final cleanup still uses the barrier.
        // Closing the exact connection revokes this lane, never another one.
        *client.client.lock().unwrap() = None;
        clients().lock().unwrap().remove(owner);
    }
}

/// Runtime teardown must also reclaim leases that never acquired an overlay.
/// The prefix comes from the trusted registry, never a public session label.
pub fn cleanup_runtime(prefix: &str) {
    let owners: Vec<_> = clients()
        .lock()
        .unwrap()
        .keys()
        .filter(|owner| owner.starts_with(prefix))
        .cloned()
        .collect();
    for owner in owners {
        cleanup_session(&owner);
    }
}

/// Only same-lifecycle actions serialize. Independent authenticated sessions
/// use independent sockets/seats and may overlap. Never retry unknown effects.
pub(crate) fn execute(
    owner: Option<String>,
    pid: u32,
    address: u64,
    action: Action,
    cancellation: ActionCancellation,
) -> Result<Value> {
    execute_with_started(owner, pid, address, action, None, cancellation)
}

pub(crate) fn execute_with_started(
    owner: Option<String>,
    pid: u32,
    address: u64,
    action: Action,
    started: Option<tokio::sync::oneshot::Sender<()>>,
    cancellation: ActionCancellation,
) -> Result<Value> {
    execute_routed(
        owner,
        pid,
        address,
        action,
        started,
        cancellation,
        DeliveryRoute::Background,
    )
}

pub(crate) fn execute_foreground(
    owner: Option<String>,
    pid: u32,
    address: u64,
    action: Action,
    cancellation: ActionCancellation,
) -> Result<Value> {
    execute_foreground_with_started(owner, pid, address, action, None, cancellation)
}

pub(crate) fn execute_foreground_with_started(
    owner: Option<String>,
    pid: u32,
    address: u64,
    action: Action,
    started: Option<tokio::sync::oneshot::Sender<()>>,
    cancellation: ActionCancellation,
) -> Result<Value> {
    execute_routed(
        owner,
        pid,
        address,
        action,
        started,
        cancellation,
        DeliveryRoute::Foreground,
    )
}

fn execute_routed(
    owner: Option<String>,
    pid: u32,
    address: u64,
    action: Action,
    started: Option<tokio::sync::oneshot::Sender<()>>,
    cancellation: ActionCancellation,
    route: DeliveryRoute,
) -> Result<Value> {
    execute_actions_routed(
        owner,
        (pid, address),
        vec![action],
        started,
        cancellation,
        route,
        false,
    )
}

pub(crate) fn execute_foreground_text(
    owner: Option<String>,
    pid: u32,
    address: u64,
    text: &str,
    cancellation: ActionCancellation,
) -> Result<Value> {
    execute_text_routed(
        owner,
        pid,
        address,
        text,
        cancellation,
        DeliveryRoute::Foreground,
    )
}

pub(crate) fn execute_background_text(
    owner: Option<String>,
    pid: u32,
    address: u64,
    text: &str,
    cancellation: ActionCancellation,
) -> Result<Value> {
    execute_text_routed(
        owner,
        pid,
        address,
        text,
        cancellation,
        DeliveryRoute::Background,
    )
}

pub(crate) fn execute_scroll(
    owner: Option<String>,
    pid: u32,
    address: u64,
    actions: Vec<Action>,
    cancellation: ActionCancellation,
) -> Result<Value> {
    execute_scroll_routed(
        owner,
        pid,
        address,
        actions,
        cancellation,
        DeliveryRoute::Background,
    )
}

pub(crate) fn execute_foreground_scroll(
    owner: Option<String>,
    pid: u32,
    address: u64,
    actions: Vec<Action>,
    cancellation: ActionCancellation,
) -> Result<Value> {
    execute_scroll_routed(
        owner,
        pid,
        address,
        actions,
        cancellation,
        DeliveryRoute::Foreground,
    )
}

/// One packet keeps the single-action reply; several run as a paced sequence
/// whose `delivered_count` counts acknowledged wheel packets, not detents.
fn execute_scroll_routed(
    owner: Option<String>,
    pid: u32,
    address: u64,
    actions: Vec<Action>,
    cancellation: ActionCancellation,
    route: DeliveryRoute,
) -> Result<Value> {
    ensure!(
        !actions.is_empty() && actions.iter().all(|a| matches!(a, Action::Scroll { .. })),
        "scroll requires wheel actions"
    );
    let sequence = actions.len() > 1;
    execute_actions_routed(
        owner,
        (pid, address),
        actions,
        None,
        cancellation,
        route,
        sequence,
    )
}

fn execute_text_routed(
    owner: Option<String>,
    pid: u32,
    address: u64,
    text: &str,
    cancellation: ActionCancellation,
    route: DeliveryRoute,
) -> Result<Value> {
    let actions = text_actions(text)?;
    ensure!(
        !actions.is_empty(),
        "{} text must not be empty",
        route.mode()
    );
    execute_actions_routed(
        owner,
        (pid, address),
        actions,
        None,
        cancellation,
        route,
        true,
    )
}

/// `target` is the exact (pid, Hyprland window address) the actions go to.
fn execute_actions_routed(
    owner: Option<String>,
    target: (u32, u64),
    actions: Vec<Action>,
    started: Option<tokio::sync::oneshot::Sender<()>>,
    cancellation: ActionCancellation,
    route: DeliveryRoute,
    text: bool,
) -> Result<Value> {
    let (pid, address) = target;
    cancellation.check()?;
    ensure!(enabled(), "Hyprland isolated input is unavailable");
    ensure!(
        pid > 0 && address > 0,
        "exact pid and window address required"
    );
    let owner = owner.context("authenticated lifecycle required")?;
    ensure!(
        route == DeliveryRoute::Background || protocol() == InputProtocol::Production,
        "foreground input requires production protocol; no downgrade is permitted"
    );
    let mut admission = Admission::Driver;
    if route == DeliveryRoute::Background && protocol() == InputProtocol::Production {
        let keyboard = actions
            .iter()
            .any(|action| matches!(action, Action::Key { .. } | Action::TextKey { .. }));
        match super::hyprland_compatibility::admit(pid, address, keyboard) {
            Ok(admitted) => admission = admitted,
            Err(reason) => return Ok(json!({"ok":false,"code":reason,"detail":reason})),
        }
    }
    let client = session_client(&owner)?;
    let mut slot = client.lock(&cancellation)?;
    if let Some(client) = slot.as_ref() {
        let lane = client.lane.context("missing claimed input lane")?;
        if client.pid != pid
            || client.address != address
            || client.path != socket_path(lane)?
            || client.protocol != protocol()
            || client.delivery_route.is_some_and(|bound| bound != route)
        {
            *slot = None;
        }
    }
    if slot.is_none() {
        *slot = Some(claim_available(|lane| {
            Client::connect(
                socket_path(lane)?,
                owner.clone(),
                pid,
                address,
                lane,
                cancellation.clone(),
            )
        })?);
    }
    slot.as_mut()
        .context("missing input connection")?
        .cancellation = cancellation;
    let mut value =
        dispatch_actions_in_slot(&mut slot, actions, started, route, text, Client::attest)?;
    if admission == Admission::User {
        value["admission"] = json!("user");
    }
    Ok(value)
}

fn dispatch_actions_in_slot(
    slot: &mut Option<Client>,
    actions: Vec<Action>,
    started: Option<tokio::sync::oneshot::Sender<()>>,
    route: DeliveryRoute,
    text: bool,
    attest: fn(&Client) -> Result<()>,
) -> Result<Value> {
    dispatch_in_slot(
        slot,
        |client| {
            if route == DeliveryRoute::Foreground {
                attest(client)?;
            }
            Ok(())
        },
        |client| {
            if !text {
                return client.execute_routed_with_attest(
                    actions.into_iter().next().context("missing input action")?,
                    started,
                    route,
                    attest,
                );
            }
            execute_text_actions(actions, route, |action| {
                client.execute_routed_with_attest(action, None, route, attest)
            })
        },
    )
}

fn execute_text_actions(
    actions: Vec<Action>,
    route: DeliveryRoute,
    mut dispatch: impl FnMut(Action) -> Result<Value>,
) -> Result<Value> {
    let mut delivered = 0u32;
    let action_count = actions.len();
    // Shared by text keys and wheel packets; only the interruption code differs.
    let interrupted_code = match actions.first() {
        Some(Action::Scroll { .. }) => "scroll_interrupted",
        _ => "text_interrupted",
    };
    for (index, action) in actions.into_iter().enumerate() {
        match dispatch(action) {
            Ok(mut reply) if reply["ok"] == false => {
                reply["effect"] = json!(if delivered > 0 { "partial" } else { "none" });
                reply["delivery"] = json!({"mode":route.mode(),"delivered_count":delivered});
                return Ok(reply);
            }
            Ok(_) => {
                delivered += 1;
                // The compositor acknowledgement is not a client-processing
                // fence. Give the target event loop a bounded turn before the
                // next character so native GTK clients do not drop a burst.
                if index + 1 < action_count {
                    let gap = operation_deadline(TEXT_ACTION_GAP);
                    std::thread::sleep(gap.saturating_duration_since(Instant::now()));
                }
            }
            Err(error) => {
                if let Some(unknown) = error.downcast_ref::<DispatchUnknown>() {
                    return Err(unknown_dispatch(
                        anyhow::anyhow!(unknown.detail.clone()),
                        delivered + unknown.acknowledged_phases,
                    ));
                }
                if delivered == 0 {
                    return Err(error);
                }
                return Ok(
                    json!({"ok":false,"code":interrupted_code,"detail":error.to_string(),
                        "effect":"partial","delivery":{"mode":route.mode(),"delivered_count":delivered}}),
                );
            }
        }
    }
    Ok(
        json!({"ok":true,"effect":"unverifiable","route":route.acknowledgement(),
            "delivery":{"mode":route.mode(),"delivered_count":delivered}}),
    )
}

fn dispatch_in_slot(
    slot: &mut Option<Client>,
    attest: impl FnOnce(&Client) -> Result<()>,
    dispatch: impl FnOnce(&mut Client) -> Result<Value>,
) -> Result<Value> {
    let lane = slot
        .as_ref()
        .and_then(|client| client.lane)
        .context("missing claimed input lane")?;
    let client = slot.as_mut().context("missing input connection")?;
    // Revalidate live compositor identity on each logical foreground call,
    // including reuse: the selected Wayland display can change while pooled.
    // An attestation failure follows the same discard path as dispatch errors.
    let mut result = attest(client).and_then(|()| dispatch(client));
    if result.as_ref().map_or(true, terminal_connection_result) {
        *slot = None;
    }
    if let Ok(value) = &mut result {
        // Report the compositor-assigned lane for diagnostics. It is not a
        // credential or a caller-selected seat.
        value["lane"] = json!(lane);
        explain_session_unavailable(value, super::hyprland::projected_unavailable);
    }
    result
}

/// `session_unavailable` alone does not tell a caller what to do. Name the
/// plugin's failed availability predicate and the routes that still work;
/// never wake the display, unlock, or retry here. For an older plugin that
/// does not name it, use only what the compositor reports: a session lock,
/// then an output in standby.
fn explain_session_unavailable(
    value: &mut Value,
    projected: impl FnOnce() -> Option<&'static str>,
) {
    let unavailable = value["ok"] == false
        && ["code", "detail", "reason"].iter().any(|field| {
            value[*field] == "session_unavailable"
                || value[*field] == "foreground_session_unavailable"
        });
    if !unavailable {
        return;
    }
    let predicate = match value["unavailable"].as_str() {
        Some(predicate) => Some(predicate.to_owned()),
        None => projected().map(str::to_owned),
    };
    if predicate.as_deref() == Some("compositor_dpms_off") {
        value["display_asleep"] = json!(true);
        value["hint"] = json!(
            "The display is powered off (DPMS standby), so Hyprland input is refused until it is \
             on. Typed browser tools (browser_navigate, browser_type, browser_click with \
             input_route dom_event) and accessibility actions do not need the display."
        );
    } else if predicate.as_deref() == Some("session_locked") {
        value["session_locked"] = json!(true);
        value["hint"] = json!(
            "The Hyprland session is locked, so input is refused until the person unlocks it. \
             Typed browser tools with input_route dom_event do not need input focus."
        );
    }
}

fn terminal_connection_result(value: &Value) -> bool {
    value["ok"] == false
        && (value["effect"] == "partial"
            || matches!(
                value["code"].as_str(),
                Some(
                    "desktop_changed"
                        | "plugin_disabled"
                        | "plugin_shutdown"
                        | "generation_exhausted"
                        | "text_interrupted"
                        | "scroll_interrupted"
                )
            ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::os::fd::FromRawFd;
    const TOKEN: &str = "0123456789abcdef0123456789abcdef";
    static POOL_TEST_LOCK: Mutex<()> = Mutex::new(());
    thread_local! {
        static TEST_ATTESTATIONS: Cell<usize> = const { Cell::new(0) };
    }

    fn record_test_attestation(_: &Client) -> Result<()> {
        TEST_ATTESTATIONS.set(TEST_ATTESTATIONS.get() + 1);
        Ok(())
    }

    fn reset_test_attestations() {
        TEST_ATTESTATIONS.set(0);
    }

    fn test_attestations() -> usize {
        TEST_ATTESTATIONS.get()
    }

    fn production_test_client() -> (Client, socket2::Socket) {
        let (mut client, peer) = test_connection();
        client.protocol = InputProtocol::Production;
        client.foreground_supported = true;
        client.lane = Some(0);
        (client, peer)
    }

    fn target_command(route: DeliveryRoute) -> &'static str {
        match route {
            DeliveryRoute::Foreground => "FOREGROUND_TARGET 1 1 2",
            DeliveryRoute::Background => "TARGET 1 1 2",
        }
    }

    fn serve_key_target(
        peer: &socket2::Socket,
        route: DeliveryRoute,
        sequence: u64,
        revision: u64,
    ) {
        let token = format!("{sequence:032x}");
        assert_eq!(read_packet(peer), target_command(route));
        peer.send(
            json!({"ok":true,"route":route.acknowledgement(),"target":token,
                "revision":revision,"width":100,"height":100})
            .to_string()
            .as_bytes(),
        )
        .unwrap();
        assert_eq!(
            read_packet(peer),
            format!("KEY {sequence} {token} {revision} 30 0")
        );
    }

    /// Send one raw packet through the production dispatch path.
    fn dispatch(
        client: &Client,
        packet: &str,
        is_drag: bool,
        started: Option<tokio::sync::oneshot::Sender<()>>,
        route: DeliveryRoute,
    ) -> Result<Value> {
        let mut started = started;
        client.dispatch_routed_with_started(packet, is_drag, &mut started, route)
    }

    fn dispatch_production_key(slot: &mut Option<Client>, route: DeliveryRoute) -> Result<Value> {
        dispatch_actions_in_slot(
            slot,
            vec![Action::Key {
                key: "a".into(),
                modifiers: vec![],
            }],
            None,
            route,
            false,
            record_test_attestation,
        )
    }

    fn scroll_values(actions: &[Action]) -> Vec<String> {
        actions
            .iter()
            .map(|action| {
                let packet = action.packet(1, TOKEN, 1, 100.0, 100.0).unwrap();
                packet.rsplit(' ').next().unwrap().to_owned()
            })
            .collect()
    }

    #[test]
    fn scroll_line_keeps_ten_units_per_detent_in_each_direction() {
        use cua_driver_contract::ScrollBy::Line;
        for (direction, axis, sign) in [
            ("up", 0, -1),
            ("down", 0, 1),
            ("left", 1, -1),
            ("right", 1, 1),
        ] {
            let actions = scroll_actions(None, direction, 3, Line).unwrap();
            assert_eq!(actions.len(), 1);
            let packet = actions[0].packet(1, TOKEN, 1, 100.0, 100.0).unwrap();
            assert_eq!(
                packet,
                format!("SCROLL 1 {TOKEN} 1 50 50 {axis} {}", 30 * sign)
            );
        }
    }

    #[test]
    fn scroll_page_is_three_detents_per_page_in_each_direction() {
        use cua_driver_contract::ScrollBy::Page;
        for (direction, sign) in [("up", -1), ("down", 1), ("left", -1), ("right", 1)] {
            let actions = scroll_actions(Some((5.0, 6.0)), direction, 2, Page).unwrap();
            assert_eq!(scroll_values(&actions), vec![(60 * sign).to_string()]);
        }
    }

    #[test]
    fn scroll_page_beyond_one_packet_is_decomposed_without_loss() {
        use cua_driver_contract::ScrollBy::{Line, Page};
        // Maximum public amount: 50 lines fit one packet; 50 pages = 150
        // detents = 100 + 50, never clamped.
        assert_eq!(
            scroll_values(&scroll_actions(None, "down", 50, Line).unwrap()),
            vec!["500"]
        );
        let actions = scroll_actions(None, "up", 50, Page).unwrap();
        assert_eq!(scroll_values(&actions), vec!["-1000", "-500"]);
        // The first packet at the protocol's |1000| limit is still valid.
        assert_eq!(
            scroll_values(&scroll_actions(None, "down", 34, Page).unwrap()),
            vec!["1000", "20"]
        );
        assert_eq!(
            scroll_values(&scroll_actions(None, "down", 33, Page).unwrap()),
            vec!["990"]
        );
    }

    #[test]
    fn scroll_rejects_invalid_amount_and_direction_before_any_packet() {
        use cua_driver_contract::ScrollBy::{Line, Page};
        for by in [Line, Page] {
            assert!(scroll_actions(None, "down", 0, by).is_err());
            assert!(scroll_actions(None, "down", 51, by).is_err());
            assert!(scroll_actions(None, "sideways", 1, by).is_err());
            assert!(scroll_actions(None, "", 1, by).is_err());
        }
        // The packet encoder keeps its own protocol bound.
        let over = Action::Scroll {
            point: None,
            direction: "down".into(),
            amount: 101,
        };
        assert!(over.packet(1, TOKEN, 1, 100.0, 100.0).is_err());
    }

    #[test]
    fn multi_packet_scroll_reports_packets_and_interruption_honestly() {
        let actions =
            scroll_actions(None, "down", 50, cua_driver_contract::ScrollBy::Page).unwrap();
        let mut calls = 0;
        let result = execute_text_actions(actions, DeliveryRoute::Foreground, |_| {
            calls += 1;
            Ok(json!({"ok":true,"effect":"unverifiable","route":"primary_foreground"}))
        })
        .unwrap();
        assert_eq!(calls, 2);
        assert_eq!(result["delivery"]["delivered_count"], 2);
        assert_eq!(result["route"], "primary_foreground");

        let actions =
            scroll_actions(None, "down", 50, cua_driver_contract::ScrollBy::Page).unwrap();
        let mut calls = 0;
        let result = execute_text_actions(actions, DeliveryRoute::Background, |_| {
            calls += 1;
            if calls == 1 {
                Ok(json!({"ok":true,"effect":"unverifiable","route":"synthetic_events"}))
            } else {
                anyhow::bail!("cancelled")
            }
        })
        .unwrap();
        assert_eq!(result["code"], "scroll_interrupted");
        assert_eq!(result["effect"], "partial");
        assert_eq!(result["delivery"]["delivered_count"], 1);
        assert!(terminal_connection_result(&result));
    }

    #[test]
    fn foreground_text_attests_each_logical_call_once_and_binds_every_key() {
        let (mut client, peer) = test_connection();
        client.protocol = InputProtocol::Production;
        let server = std::thread::spawn(move || {
            assert_eq!(read_packet(&peer), "HELLO");
            peer.send(
                json!({"ok":true,"protocol":3,"epoch":TOKEN,"foreground_target":true})
                    .to_string()
                    .as_bytes(),
            )
            .unwrap();
            assert_eq!(read_packet(&peer), "CLAIM");
            peer.send(br#"{"ok":true,"lane":0}"#).unwrap();
            for (sequence, keycode) in [(1, 30), (2, 48), (3, 46), (4, 32), (5, 18)] {
                assert_eq!(read_packet(&peer), "FOREGROUND_TARGET 1 1 2");
                let token = format!("{sequence:032x}");
                peer.send(
                    json!({"ok":true,"route":"primary_foreground","target":token,
                        "revision":sequence,"width":100,"height":100})
                    .to_string()
                    .as_bytes(),
                )
                .unwrap();
                assert_eq!(
                    read_packet(&peer),
                    format!("KEY {sequence} {token} {sequence} {keycode} 0")
                );
                peer.send(br#"{"ok":true,"effect":"unverifiable","route":"primary_foreground"}"#)
                    .unwrap();
            }
        });
        let mut handshake_attestations = 0;
        assert!(client
            .attest_and_handshake(0, |_| {
                handshake_attestations += 1;
                Ok(())
            })
            .unwrap());
        assert_eq!(handshake_attestations, 1);
        reset_test_attestations();
        let mut slot = Some(client);
        for (call, text) in ["abc", "de"].into_iter().enumerate() {
            let result = dispatch_actions_in_slot(
                &mut slot,
                text_actions(text).unwrap(),
                None,
                DeliveryRoute::Foreground,
                true,
                record_test_attestation,
            )
            .unwrap();
            assert_eq!(result["delivery"]["delivered_count"], text.len());
            assert_eq!(test_attestations(), call + 1);
            assert!(slot.is_some());
        }
        server.join().unwrap();
    }

    #[test]
    fn text_result_reports_the_selected_delivery_route() {
        for route in [DeliveryRoute::Background, DeliveryRoute::Foreground] {
            let result = execute_text_actions(text_actions("abc").unwrap(), route, |_| {
                Ok(json!({
                    "ok": true,
                    "effect": "unverifiable",
                    "route": route.acknowledgement()
                }))
            })
            .unwrap();
            assert_eq!(result["route"], route.acknowledgement());
            assert_eq!(result["delivery"]["mode"], route.mode());
            assert_eq!(result["delivery"]["delivered_count"], 3);
        }
    }

    #[test]
    fn text_dispatch_paces_acknowledged_keys() {
        let started = Instant::now();
        let result = execute_text_actions(
            text_actions("abc").unwrap(),
            DeliveryRoute::Background,
            |_| Ok(json!({"ok":true})),
        )
        .unwrap();
        assert_eq!(result["delivery"]["delivered_count"], 3);
        assert!(started.elapsed() >= TEXT_ACTION_GAP + TEXT_ACTION_GAP);
    }

    #[test]
    fn background_text_binds_each_key_to_the_exact_target() {
        reset_test_attestations();
        let (client, peer) = production_test_client();
        let server = std::thread::spawn(move || {
            for sequence in 1..=3 {
                serve_key_target(&peer, DeliveryRoute::Background, sequence, sequence);
                peer.send(br#"{"ok":true,"effect":"unverifiable","route":"synthetic_events"}"#)
                    .unwrap();
            }
        });
        let mut slot = Some(client);
        let result = dispatch_actions_in_slot(
            &mut slot,
            text_actions("aaa").unwrap(),
            None,
            DeliveryRoute::Background,
            true,
            record_test_attestation,
        )
        .unwrap();
        assert_eq!(result["route"], "synthetic_events");
        assert_eq!(
            result["delivery"],
            json!({"mode":"background","delivered_count":3})
        );
        assert_eq!(test_attestations(), 3);
        assert!(slot.is_some());
        drop(slot);
        server.join().unwrap();
    }

    fn serve_unbound_targets(peer: &socket2::Socket, count: u64) {
        for sequence in 0..count {
            assert_eq!(read_packet(peer), "TARGET 1 1 2");
            peer.send(
                json!({"ok":true,"target":format!("{sequence:032x}"),"revision":1,
                    "width":100,"height":100,"bound":false})
                .to_string()
                .as_bytes(),
            )
            .unwrap();
        }
    }

    #[test]
    fn background_action_waits_for_the_target_to_bind_a_new_seat() {
        reset_test_attestations();
        let (client, peer) = production_test_client();
        let server = std::thread::spawn(move || {
            // The seat appeared at CLAIM; the target binds it two polls later.
            serve_unbound_targets(&peer, 2);
            serve_key_target(&peer, DeliveryRoute::Background, 1, 1);
            peer.send(br#"{"ok":true,"effect":"unverifiable","route":"synthetic_events"}"#)
                .unwrap();
            peer
        });
        let mut slot = Some(client);
        let result = dispatch_production_key(&mut slot, DeliveryRoute::Background).unwrap();
        assert_eq!(result["ok"], true);
        let peer = server.join().unwrap();
        // Exactly one action was sent, after the bind; nothing else follows.
        let mut rest = [0u8; 16];
        let count = unsafe {
            libc::recv(
                peer.as_raw_fd(),
                rest.as_mut_ptr().cast(),
                rest.len(),
                libc::MSG_DONTWAIT,
            )
        };
        assert_eq!(count, -1);
    }

    #[test]
    fn background_action_stops_waiting_for_a_seat_bind_and_reports_the_refusal() {
        reset_test_attestations();
        let (client, peer) = production_test_client();
        let polls = (SEAT_BIND_WAIT.as_millis() / SEAT_BIND_POLL.as_millis()) as u64;
        let server = std::thread::spawn(move || {
            let mut targets = 0u64;
            loop {
                let packet = read_packet(&peer);
                if packet != "TARGET 1 1 2" {
                    assert_eq!(packet, format!("KEY 1 {:032x} 1 30 0", targets - 1));
                    peer.send(
                        br#"{"ok":false,"code":"client_not_bound","detail":"client_not_bound"}"#,
                    )
                    .unwrap();
                    return targets;
                }
                peer.send(
                    json!({"ok":true,"target":format!("{targets:032x}"),"revision":1,
                        "width":100,"height":100,"bound":false})
                    .to_string()
                    .as_bytes(),
                )
                .unwrap();
                targets += 1;
            }
        });
        let started = Instant::now();
        let mut slot = Some(client);
        let result = dispatch_production_key(&mut slot, DeliveryRoute::Background).unwrap();
        assert_eq!(result["code"], "client_not_bound");
        assert!(started.elapsed() >= SEAT_BIND_WAIT);
        let targets = server.join().unwrap();
        assert!(targets >= 2 && targets <= polls + 2, "{targets} selections");
    }

    #[test]
    fn foreground_selection_never_waits_for_an_agent_seat() {
        reset_test_attestations();
        let (client, peer) = production_test_client();
        let server = std::thread::spawn(move || {
            assert_eq!(read_packet(&peer), "FOREGROUND_TARGET 1 1 2");
            peer.send(
                json!({"ok":true,"route":"primary_foreground","target":format!("{:032x}", 1),
                    "revision":1,"width":100,"height":100,"bound":false})
                .to_string()
                .as_bytes(),
            )
            .unwrap();
            assert_eq!(read_packet(&peer), format!("KEY 1 {:032x} 1 30 0", 1));
            peer.send(br#"{"ok":true,"effect":"unverifiable","route":"primary_foreground"}"#)
                .unwrap();
        });
        let mut slot = Some(client);
        let result = dispatch_production_key(&mut slot, DeliveryRoute::Foreground).unwrap();
        assert_eq!(result["ok"], true);
        server.join().unwrap();
    }

    #[test]
    fn failed_call_attestation_discards_reused_slot_without_sending_packets() {
        let (mut client, peer) = test_connection();
        client.lane = Some(0);
        client.delivery_route = Some(DeliveryRoute::Foreground);
        let mut slot = Some(client);
        let error = dispatch_in_slot(
            &mut slot,
            |_| bail!("compositor identity mismatch"),
            |_| panic!("failed attestation must prevent the entire text call"),
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "compositor identity mismatch");
        assert!(slot.is_none());
        let mut byte = [0u8];
        assert_eq!(
            unsafe { libc::recv(peer.as_raw_fd(), byte.as_mut_ptr().cast(), 1, 0) },
            0
        );
    }

    #[test]
    fn failed_initial_attestation_sends_no_handshake_or_action() {
        let (mut client, peer) = test_connection();
        assert!(client
            .attest_and_handshake(0, |_| bail!("compositor identity mismatch"))
            .is_err());
        assert!(client.lane.is_none());
        drop(client);
        let mut byte = [0u8];
        assert_eq!(
            unsafe { libc::recv(peer.as_raw_fd(), byte.as_mut_ptr().cast(), 1, 0) },
            0
        );
    }

    #[test]
    fn foreground_text_stops_at_revoked_target_without_replay() {
        let (mut client, peer) = test_connection();
        client.protocol = InputProtocol::Production;
        client.foreground_supported = true;
        client.lane = Some(0);
        let server = std::thread::spawn(move || {
            assert_eq!(read_packet(&peer), "FOREGROUND_TARGET 1 1 2");
            peer.send(
                json!({"ok":true,"route":"primary_foreground","target":TOKEN,
                    "revision":1,"width":100,"height":100})
                .to_string()
                .as_bytes(),
            )
            .unwrap();
            assert_eq!(read_packet(&peer), format!("KEY 1 {TOKEN} 1 30 0"));
            peer.send(br#"{"ok":true,"effect":"unverifiable","route":"primary_foreground"}"#)
                .unwrap();
            assert_eq!(read_packet(&peer), "FOREGROUND_TARGET 1 1 2");
            peer.send(br#"{"ok":false,"code":"desktop_changed","detail":"desktop_changed"}"#)
                .unwrap();
            let mut byte = [0u8];
            assert_eq!(
                unsafe { libc::recv(peer.as_raw_fd(), byte.as_mut_ptr().cast(), 1, 0) },
                0
            );
        });
        let mut slot = Some(client);
        let result = dispatch_actions_in_slot(
            &mut slot,
            text_actions("abc").unwrap(),
            None,
            DeliveryRoute::Foreground,
            true,
            record_test_attestation,
        )
        .unwrap();
        assert_eq!(result["code"], "desktop_changed");
        assert_eq!(result["effect"], "partial");
        assert_eq!(result["delivery"]["delivered_count"], 1);
        assert!(slot.is_none());
        server.join().unwrap();
    }

    #[test]
    fn foreground_text_later_key_refusal_discards_slot_without_replay() {
        let (mut client, peer) = test_connection();
        client.protocol = InputProtocol::Production;
        client.foreground_supported = true;
        client.lane = Some(0);
        let server = std::thread::spawn(move || {
            for (sequence, keycode) in [(1, 30), (2, 48)] {
                assert_eq!(read_packet(&peer), "FOREGROUND_TARGET 1 1 2");
                peer.send(
                    json!({"ok":true,"route":"primary_foreground","target":TOKEN,
                        "revision":1,"width":100,"height":100})
                    .to_string()
                    .as_bytes(),
                )
                .unwrap();
                assert_eq!(
                    read_packet(&peer),
                    format!("KEY {sequence} {TOKEN} 1 {keycode} 0")
                );
                let reply = if sequence == 1 {
                    json!({"ok":true,"effect":"unverifiable","route":"primary_foreground"})
                } else {
                    json!({"ok":false,"code":"target_changed","detail":"target_changed"})
                };
                peer.send(reply.to_string().as_bytes()).unwrap();
            }
            let mut byte = [0u8];
            assert_eq!(
                unsafe { libc::recv(peer.as_raw_fd(), byte.as_mut_ptr().cast(), 1, 0) },
                0
            );
        });
        let mut slot = Some(client);
        let result = dispatch_actions_in_slot(
            &mut slot,
            text_actions("abc").unwrap(),
            None,
            DeliveryRoute::Foreground,
            true,
            record_test_attestation,
        )
        .unwrap();
        assert_eq!(result["code"], "target_changed");
        assert_eq!(result["effect"], "partial");
        assert_eq!(result["delivery"]["delivered_count"], 1);
        assert!(slot.is_none());
        server.join().unwrap();
    }

    #[test]
    fn background_action_still_requires_live_compositor_attestation() {
        let (mut client, peer) = test_connection();
        client.lane = Some(0);
        // This socket's peer is the test process, never the Wayland compositor.
        assert!(client
            .execute_routed_with_attest(
                Action::Key {
                    key: "a".into(),
                    modifiers: vec![]
                },
                None,
                DeliveryRoute::Background,
                Client::attest,
            )
            .is_err());
        drop(client);
        let mut byte = [0u8];
        assert_eq!(
            unsafe { libc::recv(peer.as_raw_fd(), byte.as_mut_ptr().cast(), 1, 0) },
            0
        );
    }

    #[test]
    fn foreground_requires_advertisement_and_production_without_sending_target() {
        for protocol in [InputProtocol::Production, InputProtocol::Experiment] {
            let (mut client, peer) = test_connection();
            client.protocol = protocol;
            client.foreground_supported = protocol == InputProtocol::Experiment;
            assert!(client
                .bind_target(&Action::Activate, DeliveryRoute::Foreground)
                .is_err());
            drop(client);
            let mut byte = [0u8];
            assert_eq!(
                unsafe { libc::recv(peer.as_raw_fd(), byte.as_mut_ptr().cast(), 1, 0) },
                0
            );
        }
    }

    #[test]
    fn foreground_target_checks_route_and_never_retries_background() {
        for reply in [
            json!({"ok":true,"route":"primary_foreground"}),
            json!({"ok":true,"route":"synthetic_events"}),
            json!({"ok":true}),
            json!({"ok":false,"code":"unsupported","detail":"unsupported"}),
        ] {
            let (mut client, peer) = test_connection();
            client.protocol = InputProtocol::Production;
            client.foreground_supported = true;
            let expected_ok = reply["ok"] == false || reply["route"] == "primary_foreground";
            let server = std::thread::spawn(move || {
                assert_eq!(read_packet(&peer), "FOREGROUND_TARGET 1 1 16");
                peer.send(reply.to_string().as_bytes()).unwrap();
                let mut byte = [0u8];
                assert_eq!(
                    unsafe { libc::recv(peer.as_raw_fd(), byte.as_mut_ptr().cast(), 1, 0) },
                    0
                );
            });
            assert_eq!(
                client
                    .bind_target(&Action::Activate, DeliveryRoute::Foreground)
                    .is_ok(),
                expected_ok
            );
            drop(client);
            server.join().unwrap();
        }
    }

    #[test]
    fn production_foreground_session_refusals_keep_their_predicate() {
        // The plugin's pre-activation foreground refusal: labelled.
        let mut value = json!({"ok":false,"code":"foreground_unavailable",
            "detail":"foreground_session_unavailable","unavailable":"session_locked"});
        explain_session_unavailable(&mut value, || None);
        assert_eq!(value["session_locked"], true);
        // After activation may have started, the outcome stays unknown and
        // never retries, but the fixed cause survives into the error.
        let reply = json!({"ok":false,"code":"foreground_partial_unknown",
            "detail":"foreground_session_unavailable","unavailable":"compositor_dpms_off"});
        assert_eq!(
            partial_unknown_cause(&reply),
            " (foreground_session_unavailable; unavailable: compositor_dpms_off)"
        );
        let error = unknown_dispatch(
            anyhow::anyhow!(
                "foreground activation or input may have started{}",
                partial_unknown_cause(&reply)
            ),
            1,
        );
        assert!(error.is::<DispatchUnknown>());
        assert!(error
            .to_string()
            .contains("unavailable: compositor_dpms_off"));
        // Anything but a plain identifier is dropped.
        let hostile = json!({"ok":false,"code":"foreground_partial_unknown",
            "detail":"Window \"secret\"","unavailable":"x y"});
        assert_eq!(partial_unknown_cause(&hostile), "");
    }

    #[test]
    fn session_refusals_name_the_failed_predicate_without_guessing() {
        let refusal = |predicate: Option<&str>| {
            let mut value =
                json!({"ok":false,"code":"foreground_unavailable","detail":"session_unavailable"});
            if let Some(predicate) = predicate {
                value["unavailable"] = json!(predicate);
            }
            value
        };
        // The plugin's predicate wins over any compositor projection.
        let mut value = refusal(Some("compositor_dpms_off"));
        explain_session_unavailable(&mut value, || panic!("predicate present"));
        assert_eq!(value["display_asleep"], true);
        assert!(value["hint"].as_str().unwrap().contains("dom_event"));
        let mut value = refusal(Some("session_locked"));
        explain_session_unavailable(&mut value, || Some("compositor_dpms_off"));
        assert_eq!(value["session_locked"], true);
        assert!(value.get("display_asleep").is_none());
        // Another named predicate is passed through unlabelled.
        let mut value = refusal(Some("plugin_suspended"));
        explain_session_unavailable(&mut value, || Some("compositor_dpms_off"));
        assert_eq!(value, refusal(Some("plugin_suspended")));
        // An older plugin: label only what the compositor reports. The live
        // case was a lock with the display on: never "asleep".
        let mut value = refusal(None);
        explain_session_unavailable(&mut value, || Some("session_locked"));
        assert_eq!(value["session_locked"], true);
        assert!(value.get("display_asleep").is_none());
        let mut value = refusal(None);
        explain_session_unavailable(&mut value, || Some("compositor_dpms_off"));
        assert_eq!(value["display_asleep"], true);
        let mut value = refusal(None);
        explain_session_unavailable(&mut value, || None);
        assert_eq!(value, refusal(None));
        // Not a session refusal, or a success: unchanged.
        for mut value in [
            json!({"ok":false,"code":"lane_busy","detail":"lane_busy"}),
            json!({"ok":true}),
        ] {
            let before = value.clone();
            explain_session_unavailable(&mut value, || Some("compositor_dpms_off"));
            assert_eq!(value, before);
        }
    }

    #[test]
    fn production_entry_never_retries_an_uncertain_dispatch() {
        for route in [DeliveryRoute::Foreground, DeliveryRoute::Background] {
            reset_test_attestations();
            let (client, peer) = production_test_client();
            let server = std::thread::spawn(move || {
                serve_key_target(&peer, route, 1, 11);
                peer.send(b"not-json").unwrap();
                let mut byte = [0u8];
                assert_eq!(
                    unsafe { libc::recv(peer.as_raw_fd(), byte.as_mut_ptr().cast(), 1, 0) },
                    0
                );
            });

            let mut slot = Some(client);
            let error = dispatch_production_key(&mut slot, route).unwrap_err();
            assert!(error.is::<DispatchUnknown>());
            assert!(slot.is_none());
            assert_eq!(test_attestations(), 1);
            server.join().unwrap();
        }
    }

    #[test]
    fn production_entry_never_retries_a_stale_geometry_refusal() {
        for route in [DeliveryRoute::Foreground, DeliveryRoute::Background] {
            reset_test_attestations();
            let (client, peer) = production_test_client();
            let server = std::thread::spawn(move || {
                serve_key_target(&peer, route, 1, 11);
                peer.send(br#"{"ok":false,"code":"stale_geometry","detail":"stale_geometry"}"#)
                    .unwrap();
                let mut byte = [0u8];
                assert_eq!(
                    unsafe { libc::recv(peer.as_raw_fd(), byte.as_mut_ptr().cast(), 1, 0) },
                    0
                );
            });

            let mut slot = Some(client);
            let reply = dispatch_production_key(&mut slot, route).unwrap();
            assert_eq!(reply["ok"], false);
            assert_eq!(reply["code"], "stale_geometry");
            assert_eq!(reply["detail"], "stale_geometry");
            assert_eq!(slot.as_ref().unwrap().sequence, 1);
            assert_eq!(test_attestations(), 1);
            drop(slot);
            server.join().unwrap();
        }
    }

    #[test]
    fn foreground_handshake_records_capability_and_exact_claim() {
        let (mut client, peer) = test_connection();
        client.protocol = InputProtocol::Production;
        let server = std::thread::spawn(move || {
            assert_eq!(read_packet(&peer), "HELLO");
            peer.send(
                json!({"ok":true,"protocol":3,"epoch":TOKEN,"foreground_target":true})
                    .to_string()
                    .as_bytes(),
            )
            .unwrap();
            assert_eq!(read_packet(&peer), "CLAIM");
            peer.send(br#"{"ok":true,"lane":0}"#).unwrap();
        });
        assert!(client.handshake(0).unwrap());
        assert!(client.foreground_supported);
        server.join().unwrap();
    }

    #[test]
    fn foreground_drag_refusal_preserves_started_phase_and_foreground_count() {
        let (client, peer) = test_connection();
        let server = std::thread::spawn(move || {
            assert_eq!(read_packet(&peer), "DRAG synthetic");
            peer.send(br#"{"ok":true,"phase":"started"}"#).unwrap();
            peer.send(br#"{"ok":false,"code":"cancelled","detail":"cancelled"}"#)
                .unwrap();
        });
        let (started, acknowledgement) = tokio::sync::oneshot::channel();
        let reply = dispatch(
            &client,
            "DRAG synthetic",
            true,
            Some(started),
            DeliveryRoute::Foreground,
        )
        .unwrap();
        assert!(acknowledgement.blocking_recv().is_ok());
        assert_eq!(reply["effect"], "partial");
        assert_eq!(
            reply["delivery"],
            json!({"mode":"foreground","delivered_count":1})
        );
        server.join().unwrap();
    }

    #[test]
    fn foreground_action_cannot_acknowledge_background_delivery() {
        let (client, peer) = test_connection();
        let server = std::thread::spawn(move || {
            assert_eq!(read_packet(&peer), "KEY synthetic");
            peer.send(br#"{"ok":true,"effect":"unverifiable","route":"synthetic_events"}"#)
                .unwrap();
        });
        assert!(dispatch(
            &client,
            "KEY synthetic",
            false,
            None,
            DeliveryRoute::Foreground
        )
        .unwrap_err()
        .is::<DispatchUnknown>());
        server.join().unwrap();
    }

    #[test]
    fn foreground_partial_unknown_keeps_only_proven_acknowledgements() {
        for started in [false, true] {
            let (client, peer) = test_connection();
            let packet = if started {
                "DRAG synthetic"
            } else {
                "KEY synthetic"
            };
            let server = std::thread::spawn(move || {
                assert_eq!(read_packet(&peer), packet);
                if started {
                    peer.send(br#"{"ok":true,"phase":"started"}"#).unwrap();
                }
                peer.send(br#"{"ok":false,"code":"foreground_partial_unknown","detail":"foreground_partial_unknown"}"#).unwrap();
                let mut byte = [0u8];
                assert_eq!(
                    unsafe { libc::recv(peer.as_raw_fd(), byte.as_mut_ptr().cast(), 1, 0) },
                    0
                );
            });
            let error =
                dispatch(&client, packet, started, None, DeliveryRoute::Foreground).unwrap_err();
            assert_eq!(
                error
                    .downcast_ref::<DispatchUnknown>()
                    .unwrap()
                    .acknowledged_phases,
                u32::from(started)
            );
            drop(client);
            server.join().unwrap();
        }
    }

    #[test]
    fn foreground_text_partial_unknown_counts_prior_completed_keys() {
        let (client, peer) = test_connection();
        let server = std::thread::spawn(move || {
            assert_eq!(read_packet(&peer), "KEY synthetic");
            peer.send(br#"{"ok":true,"effect":"unverifiable","route":"primary_foreground"}"#)
                .unwrap();
            assert_eq!(read_packet(&peer), "KEY synthetic");
            peer.send(br#"{"ok":false,"code":"foreground_partial_unknown","detail":"foreground_partial_unknown"}"#).unwrap();
            let mut byte = [0u8];
            assert_eq!(
                unsafe { libc::recv(peer.as_raw_fd(), byte.as_mut_ptr().cast(), 1, 0) },
                0
            );
        });
        let error = execute_text_actions(
            text_actions("abc").unwrap(),
            DeliveryRoute::Foreground,
            |_| {
                dispatch(
                    &client,
                    "KEY synthetic",
                    false,
                    None,
                    DeliveryRoute::Foreground,
                )
            },
        )
        .unwrap_err();
        assert_eq!(
            error
                .downcast_ref::<DispatchUnknown>()
                .unwrap()
                .acknowledged_phases,
            1
        );
        drop(client);
        server.join().unwrap();
    }

    #[test]
    fn foreground_unknown_code_does_not_change_background_refusals() {
        let (client, peer) = test_connection();
        let server = std::thread::spawn(move || {
            assert_eq!(read_packet(&peer), "KEY synthetic");
            peer.send(br#"{"ok":false,"code":"foreground_partial_unknown","detail":"foreground_partial_unknown"}"#).unwrap();
        });
        let reply = dispatch(
            &client,
            "KEY synthetic",
            false,
            None,
            DeliveryRoute::Background,
        )
        .unwrap();
        assert_eq!(reply["ok"], false);
        assert_eq!(reply["code"], "foreground_partial_unknown");
        server.join().unwrap();
    }

    #[test]
    fn hyprland_text_is_bounded_and_fully_prevalidated() {
        let too_much = "foreground_unavailable: Hyprland text takes at most 4096 ASCII bytes; \
             nothing was typed";
        for (text, refusal) in [
            ("valid prefix\u{00e9}".to_owned(), too_much),
            ("a".repeat(4097), too_much),
            (
                "valid prefix\0".to_owned(),
                "foreground_unavailable: control character U+0000 cannot be typed; nothing was typed",
            ),
            (
                "\u{007f}".to_owned(),
                "foreground_unavailable: control character U+007F cannot be typed; nothing was typed",
            ),
        ] {
            let error = text_actions(&text).err().map(|error| error.to_string());
            assert_eq!(error.as_deref(), Some(refusal));
        }
        assert_eq!(text_actions("a\r\nb").unwrap().len(), 3);
        assert_eq!(text_actions(&"a".repeat(4096)).unwrap().len(), 4096);
        let actions = text_actions("Aa!? \t\n").unwrap();
        let packets: Vec<_> = actions
            .into_iter()
            .map(|action| action.packet(1, TOKEN, 1, 1.0, 1.0).unwrap())
            .collect();
        for (packet, suffix) in packets
            .iter()
            .zip(["30 1", "30 0", "2 1", "53 1", "57 0", "15 0", "28 0"])
        {
            assert_eq!(*packet, format!("KEY 1 {TOKEN} 1 {suffix}"));
        }
        assert_eq!(
            text_actions(&(32u8..127).map(char::from).collect::<String>())
                .unwrap()
                .len(),
            95
        );
    }

    #[test]
    fn foreground_text_stops_after_refusal_or_cancellation_without_replay() {
        for cancel in [false, true] {
            let mut calls = 0;
            let reply = execute_text_actions(
                text_actions("abc").unwrap(),
                DeliveryRoute::Foreground,
                |_| {
                    calls += 1;
                    match calls {
                        1 => Ok(json!({"ok":true})),
                        2 if cancel => Err(ActionCancelled.into()),
                        2 => Ok(
                            json!({"ok":false,"code":"target_changed","detail":"target_changed"}),
                        ),
                        _ => panic!("replayed text after interrupted dispatch"),
                    }
                },
            )
            .unwrap();
            assert_eq!(calls, 2);
            assert_eq!(reply["ok"], false);
            assert_eq!(reply["effect"], "partial");
            assert_eq!(
                reply["delivery"],
                json!({"mode":"foreground","delivered_count":1})
            );
            assert!(terminal_connection_result(&reply));
        }
    }

    #[test]
    fn cancelled_foreground_target_sends_no_input() {
        let (mut client, peer) = test_connection();
        client.protocol = InputProtocol::Production;
        client.foreground_supported = true;
        let (guard, cancellation) = ActionCancellation::invocation();
        client.cancellation = cancellation;
        drop(guard);
        assert!(client
            .bind_target(&Action::Activate, DeliveryRoute::Foreground)
            .unwrap_err()
            .is::<ActionCancelled>());
        drop(client);
        let mut byte = [0u8];
        assert_eq!(
            unsafe { libc::recv(peer.as_raw_fd(), byte.as_mut_ptr().cast(), 1, 0) },
            0
        );
    }

    #[test]
    fn revoked_connections_are_dropped_without_replaying_the_action() {
        for code in [
            "desktop_changed",
            "plugin_disabled",
            "plugin_shutdown",
            "generation_exhausted",
        ] {
            assert!(terminal_connection_result(
                &json!({"ok": false, "code": code})
            ));
        }
        for value in [
            json!({"ok": true}),
            json!({"ok": false, "code": "pending_operator_approval"}),
            json!({"ok": false, "code": "primary_target_busy"}),
            json!({"ok": false, "code": "target_changed", "effect": "none"}),
        ] {
            assert!(!terminal_connection_result(&value));
        }
    }

    #[test]
    fn independent_lifecycles_have_bounded_serialization_slots_and_cleanup() {
        let _pool_test = POOL_TEST_LOCK.lock().unwrap();
        assert!(session_client("").is_err());
        assert!(session_client("default").is_err());
        let a = session_client("input-pool-test-a").unwrap();
        let b = session_client("input-pool-test-b").unwrap();
        let pool = Arc::new(Mutex::new([None, None]));
        *a.client.lock().unwrap() = Some(claim_available(|lane| fake_claim(lane, &pool)).unwrap());
        *b.client.lock().unwrap() = Some(claim_available(|lane| fake_claim(lane, &pool)).unwrap());
        assert!(!Arc::ptr_eq(&a, &b));
        assert!(Arc::ptr_eq(
            &a,
            &session_client("input-pool-test-a").unwrap()
        ));
        assert!(session_client("input-pool-test-c")
            .err()
            .unwrap()
            .is::<LaneBusy>());
        let a_lock = a.client.lock().unwrap();
        // No global action mutex: another seat remains independently usable.
        assert!(b.client.try_lock().is_ok());
        drop(a_lock);
        cleanup_session("input-pool-test-a");
        let c = session_client("input-pool-test-c").unwrap();
        assert!(!Arc::ptr_eq(&c, &a));
        let reclaimed = claim_available(|lane| fake_claim(lane, &pool)).unwrap();
        assert_eq!(reclaimed.lane, Some(0));
        *c.client.lock().unwrap() = Some(reclaimed);
        assert!(Arc::ptr_eq(
            &b,
            &session_client("input-pool-test-b").unwrap()
        ));
        cleanup_session("input-pool-test-b");
        cleanup_session("input-pool-test-c");
        let runtime = session_client("__cua_runtime_test:pending").unwrap();
        let other = session_client("__cua_runtime_other:pending").unwrap();
        cleanup_runtime("__cua_runtime_test:");
        assert!(Arc::ptr_eq(
            &other,
            &session_client("__cua_runtime_other:pending").unwrap()
        ));
        let reused = session_client("input-pool-test-reused").unwrap();
        assert!(!Arc::ptr_eq(&reused, &runtime));
        cleanup_session("__cua_runtime_other:pending");
        cleanup_session("input-pool-test-reused");
    }

    #[test]
    fn failed_owners_do_not_exhaust_local_lanes() {
        let _pool_test = POOL_TEST_LOCK.lock().unwrap();
        for failure in ["connect", "HELLO", "CLAIM"] {
            for owner in ["input-failed-a", "input-failed-b"] {
                let client = session_client(owner).unwrap();
                let mut slot = client.client.lock().unwrap();
                let mut attempts = Vec::new();
                let result = claim_available(|lane| {
                    attempts.push(lane);
                    if failure == "connect" {
                        bail!("connection unavailable");
                    }
                    let (mut client, peer) = test_connection();
                    let server = std::thread::spawn(move || {
                        assert_eq!(read_packet(&peer), "HELLO");
                        if failure == "CLAIM" {
                            peer.send(hello_reply().to_string().as_bytes()).unwrap();
                            assert_eq!(read_packet(&peer), "CLAIM");
                        }
                        peer.send(b"not-json").unwrap();
                    });
                    let result = client.handshake(lane);
                    server.join().unwrap();
                    result.map(|claimed| claimed.then_some(client))
                });
                assert!(result.is_err());
                assert_eq!(attempts, [0]);
                *slot = result.ok();
            }
            let pool = Arc::new(Mutex::new([None, None]));
            let third = session_client("input-failed-third").unwrap();
            *third.client.lock().unwrap() =
                Some(claim_available(|lane| fake_claim(lane, &pool)).unwrap());
            assert_eq!(third.client.lock().unwrap().as_ref().unwrap().lane, Some(0));
            cleanup_session("input-failed-third");
            cleanup_session("input-failed-a");
            cleanup_session("input-failed-b");
        }
    }

    #[test]
    fn failed_reconnect_reclaims_only_the_empty_owner() {
        let _pool_test = POOL_TEST_LOCK.lock().unwrap();
        let pool = Arc::new(Mutex::new([None, None]));
        for owner in ["input-reconnect-a", "input-reconnect-b"] {
            let client = session_client(owner).unwrap();
            *client.client.lock().unwrap() =
                Some(claim_available(|lane| fake_claim(lane, &pool)).unwrap());
        }
        assert!(session_client("input-reconnect-c")
            .err()
            .unwrap()
            .is::<LaneBusy>());
        {
            let client = session_client("input-reconnect-a").unwrap();
            let mut slot = client.client.lock().unwrap();
            *slot = None;
            assert!(claim_available(|_| bail!("reconnect unavailable")).is_err());
        }
        let c = session_client("input-reconnect-c").unwrap();
        *c.client.lock().unwrap() = Some(claim_available(|lane| fake_claim(lane, &pool)).unwrap());
        assert_eq!(c.client.lock().unwrap().as_ref().unwrap().lane, Some(0));
        let b = session_client("input-reconnect-b").unwrap();
        assert_eq!(b.client.lock().unwrap().as_ref().unwrap().lane, Some(1));
        for owner in [
            "input-reconnect-a",
            "input-reconnect-b",
            "input-reconnect-c",
        ] {
            cleanup_session(owner);
        }
    }

    #[test]
    fn closed_idle_peers_do_not_exhaust_local_lanes() {
        let _pool_test = POOL_TEST_LOCK.lock().unwrap();
        let pool = Arc::new(Mutex::new([None, None]));
        for owner in ["input-idle-a", "input-idle-b"] {
            let client = session_client(owner).unwrap();
            *client.client.lock().unwrap() =
                Some(claim_available(|lane| fake_claim(lane, &pool)).unwrap());
        }
        assert!(session_client("input-idle-c")
            .err()
            .unwrap()
            .is::<LaneBusy>());
        // The compositor revokes both idle connections; neither owner calls
        // again to discover EOF or explicitly clean up its cached client.
        *pool.lock().unwrap() = [None, None];
        let c = session_client("input-idle-c").unwrap();
        *c.client.lock().unwrap() = Some(claim_available(|lane| fake_claim(lane, &pool)).unwrap());
        assert_eq!(c.client.lock().unwrap().as_ref().unwrap().lane, Some(0));
        let clients = clients().lock().unwrap();
        assert!(!clients.contains_key("input-idle-a"));
        assert!(!clients.contains_key("input-idle-b"));
        drop(clients);
        cleanup_session("input-idle-c");
    }

    #[test]
    fn same_owner_resumes_after_idle_eof_under_the_existing_mutex() {
        let _pool_test = POOL_TEST_LOCK.lock().unwrap();
        let owner = "input-idle-resume";
        let session = session_client(owner).unwrap();
        let (mut client, peer) = test_connection();
        client.lane = Some(0);
        let (previous_guard, previous_cancellation) = ActionCancellation::invocation();
        client.cancellation = previous_cancellation;
        *session.client.lock().unwrap() = Some(client);
        drop(previous_guard);
        drop(peer);

        let resumed = session_client(owner).unwrap();
        assert!(Arc::ptr_eq(&session, &resumed));
        let (_guard, cancellation) = ActionCancellation::invocation();
        let mut slot = resumed.lock(&cancellation).unwrap();
        assert!(
            slot.is_none(),
            "closed idle peer must be discarded before dispatch"
        );
        assert!(session.client.try_lock().is_err());
        let (mut replacement, peer) = test_connection();
        replacement.cancellation = cancellation;
        let server = std::thread::spawn(move || {
            assert_eq!(read_packet(&peer), "HELLO");
            peer.send(hello_reply().to_string().as_bytes()).unwrap();
            assert_eq!(read_packet(&peer), "CLAIM");
            peer.send(br#"{"ok":true,"lane":0}"#).unwrap();
            assert_eq!(read_packet(&peer), "TARGET synthetic");
            peer.send(br#"{"ok":true}"#).unwrap();
            assert_eq!(read_packet(&peer), "CLICK synthetic");
            peer.send(br#"{"ok":true,"effect":"unverifiable","route":"synthetic_events"}"#)
                .unwrap();
            // Keep the peer open until the reply has been consumed.
            let mut byte = [0u8];
            assert_eq!(
                unsafe { libc::recv(peer.as_raw_fd(), byte.as_mut_ptr().cast(), 1, 0) },
                0
            );
        });
        let mut replacement = Some(replacement);
        let mut claims = 0;
        *slot = Some(
            claim_available(|lane| {
                claims += 1;
                let mut client = replacement.take().unwrap();
                assert!(client.handshake(lane)?);
                Ok(Some(client))
            })
            .unwrap(),
        );
        let reply = dispatch_in_slot(
            &mut slot,
            |_| Ok(()),
            |client| {
                client.request("TARGET synthetic")?;
                dispatch(
                    client,
                    "CLICK synthetic",
                    false,
                    None,
                    DeliveryRoute::Background,
                )
            },
        )
        .unwrap();
        assert_eq!(claims, 1);
        assert_eq!(reply["ok"], true);
        assert_eq!(reply["lane"], 0);
        drop(slot);
        cleanup_session(owner);
        server.join().unwrap();
    }

    #[test]
    fn uncertain_io_after_reuse_is_an_error_without_replay() {
        for malformed_reply in [false, true] {
            let (mut client, peer) = test_connection();
            client.lane = Some(0);
            let session = SessionClient {
                client: Mutex::new(Some(client)),
            };
            let mut slot = session.lock(&ActionCancellation::default()).unwrap();
            assert!(slot.is_some(), "a live peer must remain reusable");
            let server = std::thread::spawn(move || {
                assert_eq!(read_packet(&peer), "CLICK synthetic");
                if malformed_reply {
                    peer.send(b"not-json").unwrap();
                } else {
                    peer.shutdown(std::net::Shutdown::Write).unwrap();
                }
                // The uncertain connection must close without another packet.
                let mut byte = [0u8];
                assert_eq!(
                    unsafe { libc::recv(peer.as_raw_fd(), byte.as_mut_ptr().cast(), 1, 0) },
                    0
                );
            });
            let mut dispatches = 0;
            let error = dispatch_in_slot(
                &mut slot,
                |_| Ok(()),
                |client| {
                    dispatches += 1;
                    dispatch(
                        client,
                        "CLICK synthetic",
                        false,
                        None,
                        DeliveryRoute::Background,
                    )
                },
            )
            .unwrap_err();
            assert!(error.is::<DispatchUnknown>());
            assert_eq!(dispatches, 1);
            assert!(slot.is_none());
            server.join().unwrap();
        }
    }

    #[test]
    fn live_idle_peers_with_pending_packets_keep_their_lanes() {
        let _pool_test = POOL_TEST_LOCK.lock().unwrap();
        let pool = Arc::new(Mutex::new([None, None]));
        for owner in ["input-live-a", "input-live-b"] {
            let client = session_client(owner).unwrap();
            *client.client.lock().unwrap() =
                Some(claim_available(|lane| fake_claim(lane, &pool)).unwrap());
        }
        {
            let pool = pool.lock().unwrap();
            pool[0].as_ref().unwrap().send(b"").unwrap();
            pool[1].as_ref().unwrap().send(b"pending reply").unwrap();
        }
        assert!(session_client("input-live-c")
            .err()
            .unwrap()
            .is::<LaneBusy>());
        // Reclaim only the closed peer, preserving the other idle client.
        pool.lock().unwrap()[0] = None;
        let c = session_client("input-live-c").unwrap();
        *c.client.lock().unwrap() = Some(claim_available(|lane| fake_claim(lane, &pool)).unwrap());
        assert_eq!(c.client.lock().unwrap().as_ref().unwrap().lane, Some(0));
        let b = session_client("input-live-b").unwrap();
        let slot = b.client.lock().unwrap();
        assert_eq!(slot.as_ref().unwrap().lane, Some(1));
        assert_eq!(read_packet(&slot.as_ref().unwrap().socket), "pending reply");
        drop(slot);
        cleanup_session("input-live-b");
        cleanup_session("input-live-c");
    }

    #[test]
    fn pending_same_owner_callers_keep_their_serialization_slot() {
        let _pool_test = POOL_TEST_LOCK.lock().unwrap();
        let owner = "input-pending-a";
        let active = session_client(owner).unwrap();
        let (client, peer) = test_connection();
        *active.client.lock().unwrap() = Some(client);
        // Even a conclusively closed socket must not replace the mutex while
        // active or queued callers still hold this owner's serialization slot.
        drop(peer);
        let slot = active.client.lock().unwrap();
        let queued = session_client(owner).unwrap();
        let (ready, waiting) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn(move || {
            ready.send(()).unwrap();
            let _slot = queued.client.lock().unwrap();
            released.recv().unwrap();
        });
        waiting.recv().unwrap();
        let b = session_client("input-pending-b").unwrap();
        assert!(session_client("input-pending-c")
            .err()
            .unwrap()
            .is::<LaneBusy>());
        assert!(Arc::ptr_eq(&active, &session_client(owner).unwrap()));
        drop(slot);
        drop(active);
        assert!(session_client("input-pending-c")
            .err()
            .unwrap()
            .is::<LaneBusy>());
        release.send(()).unwrap();
        waiter.join().unwrap();
        let c = session_client("input-pending-c").unwrap();
        assert!(Arc::ptr_eq(&b, &session_client("input-pending-b").unwrap()));
        drop(c);
        for owner in [owner, "input-pending-b", "input-pending-c"] {
            cleanup_session(owner);
        }
    }

    #[test]
    fn hover_is_an_exact_bounded_background_packet() {
        let hover = Action::Hover { x: 2.5, y: 3.0 };
        assert_eq!(hover.capability(), 32);
        assert_eq!(
            hover.packet(7, TOKEN, 4, 100.0, 80.0).unwrap(),
            format!("HOVER 7 {TOKEN} 4 2.5 3")
        );
        for (x, y) in [(f64::NAN, 1.0), (-1.0, 1.0), (100.0, 1.0), (1.0, 80.0)] {
            assert!(Action::Hover { x, y }
                .packet(1, TOKEN, 1, 100.0, 80.0)
                .is_err());
        }
    }

    #[test]
    fn hover_needs_the_plugin_advertisement_and_sends_nothing_without_it() {
        let (mut client, peer) = production_test_client();
        client.hover_supported = false;
        let reply = client
            .execute_routed_with_attest(
                Action::Hover { x: 1.0, y: 1.0 },
                None,
                DeliveryRoute::Background,
                record_test_attestation,
            )
            .unwrap();
        assert_eq!(reply["ok"], false);
        assert_eq!(reply["code"], HOVER_UNSUPPORTED);
        drop(client);
        let mut byte = [0u8];
        assert_eq!(
            unsafe { libc::recv(peer.as_raw_fd(), byte.as_mut_ptr().cast(), 1, 0) },
            0,
            "an unadvertised hover must not bind a target"
        );
    }

    #[test]
    fn hover_is_never_foreground_input() {
        let (mut client, _peer) = production_test_client();
        client.hover_supported = true;
        assert!(client
            .execute_routed_with_attest(
                Action::Hover { x: 1.0, y: 1.0 },
                None,
                DeliveryRoute::Foreground,
                record_test_attestation,
            )
            .is_err());
    }

    #[test]
    fn handshake_reads_the_hover_advertisement() {
        for (hello, expected) in [
            (
                json!({"ok":true,"protocol":3,"epoch":TOKEN,"foreground_target":true,"hover":true}),
                true,
            ),
            (
                json!({"ok":true,"protocol":3,"epoch":TOKEN,"foreground_target":true}),
                false,
            ),
        ] {
            let (mut client, peer) = test_connection();
            client.protocol = InputProtocol::Production;
            let server = std::thread::spawn(move || {
                assert_eq!(read_packet(&peer), "HELLO");
                peer.send(hello.to_string().as_bytes()).unwrap();
                assert_eq!(read_packet(&peer), "CLAIM");
                peer.send(br#"{"ok":true,"lane":0}"#).unwrap();
                if !expected {
                    return;
                }
                assert_eq!(read_packet(&peer), "TARGET 1 1 32");
                peer.send(
                    json!({"ok":true,"target":TOKEN,"revision":2,"width":100,"height":100})
                        .to_string()
                        .as_bytes(),
                )
                .unwrap();
                assert_eq!(read_packet(&peer), format!("HOVER 1 {TOKEN} 2 10 20"));
                peer.send(br#"{"ok":true,"effect":"unverifiable","route":"synthetic_events"}"#)
                    .unwrap();
            });
            assert!(client.attest_and_handshake(0, |_| Ok(())).unwrap());
            assert_eq!(client.hover_supported, expected);
            if expected {
                let reply = client
                    .execute_routed_with_attest(
                        Action::Hover { x: 10.0, y: 20.0 },
                        None,
                        DeliveryRoute::Background,
                        record_test_attestation,
                    )
                    .unwrap();
                assert_eq!(reply["ok"], true);
            }
            server.join().unwrap();
        }
    }

    #[test]
    fn click_is_exact_and_maps_right_button() {
        assert_eq!(
            Action::Click {
                x: 2.5,
                y: 3.0,
                button: 3,
                count: 2
            }
            .packet(7, TOKEN, 4, 100.0, 80.0)
            .unwrap(),
            format!("CLICK 7 {TOKEN} 4 2.5 3 273 2")
        );
    }

    #[test]
    fn unsafe_geometry_and_unsupported_actions_refuse() {
        for x in [f64::NAN, f64::INFINITY, -1.0, 100.0] {
            assert!(Action::Click {
                x,
                y: 1.0,
                button: 1,
                count: 1
            }
            .packet(1, TOKEN, 1, 100.0, 80.0)
            .is_err());
        }
        assert!(Action::Key {
            key: "🙂".into(),
            modifiers: vec![]
        }
        .packet(1, TOKEN, 1, 100.0, 80.0)
        .is_err());
        assert!(Action::Drag {
            from: (1.0, 1.0),
            to: (2.0, 2.0),
            duration_ms: 2001
        }
        .packet(1, TOKEN, 1, 100.0, 80.0)
        .is_err());
    }

    #[test]
    fn hotkey_and_scroll_are_bounded_complete_packets() {
        assert_eq!(
            Action::Key {
                key: "a".into(),
                modifiers: vec!["ctrl".into(), "shift".into()]
            }
            .packet(2, TOKEN, 8, 100.0, 80.0)
            .unwrap(),
            format!("KEY 2 {TOKEN} 8 30 3")
        );
        assert_eq!(
            Action::Scroll {
                point: None,
                direction: "up".into(),
                amount: 3
            }
            .packet(3, TOKEN, 8, 100.0, 80.0)
            .unwrap(),
            format!("SCROLL 3 {TOKEN} 8 50 40 0 -30")
        );
    }

    #[test]
    fn malformed_responses_and_tokens_refuse() {
        assert!(validate_reply(&json!({"ok": false})).is_err());
        assert!(validate_reply(
            &json!({"ok":false,"code":"permission_required","detail":"pending"})
        )
        .is_ok());
        assert!(hex_field(&json!({"target":"../invalid"}), "target").is_err());
        assert_eq!(
            hex_field(&json!({"target":TOKEN}), "target").unwrap(),
            TOKEN
        );
    }

    fn test_connection() -> (Client, socket2::Socket) {
        let mut fds = [-1; 2];
        assert_eq!(
            unsafe {
                libc::socketpair(
                    libc::AF_UNIX,
                    libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC,
                    0,
                    fds.as_mut_ptr(),
                )
            },
            0
        );
        let socket = unsafe { socket2::Socket::from_raw_fd(fds[0]) };
        let peer = unsafe { socket2::Socket::from_raw_fd(fds[1]) };
        socket.set_nonblocking(true).unwrap();
        peer.set_read_timeout(Some(TIMEOUT)).unwrap();
        (
            Client {
                socket,
                cancellation: ActionCancellation::default(),
                protocol: InputProtocol::Experiment,
                foreground_supported: false,
                hover_supported: false,
                delivery_route: None,
                lane: None,
                owner: "input-unregistered-test-client".into(),
                path: PathBuf::new(),
                pid: 1,
                address: 1,
                epoch: TOKEN.into(),
                challenge: TOKEN.into(),
                sequence: 0,
            },
            peer,
        )
    }

    fn read_packet(peer: &socket2::Socket) -> String {
        let mut bytes = [0u8; MAX_PACKET];
        let count =
            unsafe { libc::recv(peer.as_raw_fd(), bytes.as_mut_ptr().cast(), bytes.len(), 0) };
        assert!(count > 0);
        String::from_utf8(bytes[..count as usize].to_vec()).unwrap()
    }

    #[test]
    fn peer_closure_probe_is_nonblocking_and_does_not_consume_packets() {
        let (client, peer) = test_connection();
        let started = Instant::now();
        assert!(!client.peer_closed());
        assert!(started.elapsed() < TIMEOUT);

        peer.send(b"").unwrap();
        peer.send(b"pending reply").unwrap();
        assert!(!client.peer_closed());
        assert!(!client.peer_closed());
        let mut byte = [0u8];
        assert_eq!(
            unsafe {
                libc::recv(
                    client.socket.as_raw_fd(),
                    byte.as_mut_ptr().cast(),
                    byte.len(),
                    libc::MSG_DONTWAIT,
                )
            },
            0
        );
        assert_eq!(read_packet(&client.socket), "pending reply");
        assert!(!client.peer_closed());

        peer.send(b"last reply").unwrap();
        drop(peer);
        assert!(client.peer_closed());
        assert_eq!(read_packet(&client.socket), "last reply");
        assert!(client.peer_closed());
    }

    #[test]
    fn peer_write_shutdown_is_conclusive_even_with_a_pending_empty_packet() {
        let (client, peer) = test_connection();
        peer.send(b"").unwrap();
        peer.shutdown(std::net::Shutdown::Write).unwrap();
        assert!(client.peer_closed());
    }

    #[tokio::test]
    // Holding the lane's std mutex across the awaits is the scenario under
    // test: the queued call contends for it from a blocking-pool thread, never
    // from this runtime, so the lint's deadlock does not apply.
    #[allow(clippy::await_holding_lock)]
    async fn aborted_queued_invocation_never_targets_or_changes_the_active_connection() {
        let (client, peer) = test_connection();
        let session = Arc::new(SessionClient {
            client: Mutex::new(Some(client)),
        });
        let first = session.client.lock().unwrap();
        let queued = session.clone();
        let (started, waiting) = tokio::sync::oneshot::channel();
        let (finished, done) = tokio::sync::oneshot::channel();
        let call = tokio::spawn(async move {
            let (_guard, cancellation) = ActionCancellation::invocation();
            tokio::task::spawn_blocking(move || {
                started.send(()).unwrap();
                let result = queued
                    .lock(&cancellation)
                    .and_then(|slot| slot.as_ref().unwrap().request("TARGET synthetic"));
                finished.send(result).unwrap();
            })
            .await
            .unwrap();
        });
        waiting.await.unwrap();
        call.abort();
        assert!(call.await.unwrap_err().is_cancelled());
        // The canceled queue entry exits even while the first owns the lane.
        assert!(tokio::time::timeout(Duration::from_secs(1), done)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err()
            .is::<ActionCancelled>());
        assert!(first.is_some());
        drop(first);
        let mut byte = [0u8];
        assert_eq!(
            unsafe {
                libc::recv(
                    peer.as_raw_fd(),
                    byte.as_mut_ptr().cast(),
                    1,
                    libc::MSG_DONTWAIT,
                )
            },
            -1
        );
        assert_eq!(
            std::io::Error::last_os_error().kind(),
            std::io::ErrorKind::WouldBlock
        );
        // The first connection is still usable; cancellation didn't clear it.
        peer.send(br#"{"ok":true}"#).unwrap();
        assert_eq!(
            session
                .client
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .receive(Instant::now() + TIMEOUT)
                .unwrap()["ok"],
            true
        );
    }

    #[tokio::test]
    async fn aborted_acknowledged_drag_disconnects_only_its_own_lane_without_replay() {
        let (mut client, peer) = test_connection();
        client.lane = Some(0);
        let (other, other_peer) = test_connection();
        let (started, acknowledged) = tokio::sync::oneshot::channel();
        let (finished, done) = tokio::sync::oneshot::channel();
        let server = std::thread::spawn(move || {
            assert_eq!(read_packet(&peer), "DRAG synthetic");
            peer.send(br#"{"ok":true,"phase":"started"}"#).unwrap();
            let mut bytes = [0u8; MAX_PACKET];
            // EOF is the plugin's connection-scoped revoke/release signal.
            // There must be no replay or unrelated release packet.
            assert_eq!(
                unsafe { libc::recv(peer.as_raw_fd(), bytes.as_mut_ptr().cast(), bytes.len(), 0) },
                0
            );
        });
        let call = tokio::spawn(async move {
            let (_guard, cancellation) = ActionCancellation::invocation();
            tokio::task::spawn_blocking(move || {
                client.cancellation = cancellation;
                let mut slot = Some(client);
                let result = dispatch_in_slot(
                    &mut slot,
                    |_| Ok(()),
                    |client| {
                        dispatch(
                            client,
                            "DRAG synthetic",
                            true,
                            Some(started),
                            DeliveryRoute::Background,
                        )
                    },
                );
                assert!(slot.is_none());
                finished.send(result).unwrap();
            })
            .await
            .unwrap();
        });
        acknowledged.await.unwrap();
        call.abort();
        assert!(call.await.unwrap_err().is_cancelled());
        let error = tokio::time::timeout(Duration::from_secs(1), done)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        assert_eq!(
            error
                .downcast_ref::<DispatchUnknown>()
                .unwrap()
                .acknowledged_phases,
            1
        );
        server.join().unwrap();
        other_peer.send(br#"{"ok":true}"#).unwrap();
        assert_eq!(other.receive(Instant::now() + TIMEOUT).unwrap()["ok"], true);
    }

    fn hello_reply() -> Value {
        json!({"ok":true,"protocol":0,"epoch":TOKEN,"challenge":TOKEN})
    }

    #[test]
    fn canceled_invocation_cannot_send_on_a_ready_socket() {
        let (mut client, peer) = test_connection();
        let (guard, cancellation) = ActionCancellation::invocation();
        client.cancellation = cancellation;
        drop(guard);
        for packet in [
            "HELLO",
            "CLAIM",
            "TARGET synthetic",
            "CLICK synthetic",
            "DRAG synthetic",
        ] {
            assert!(client.request(packet).unwrap_err().is::<ActionCancelled>());
        }
        let mut byte = [0u8];
        assert_eq!(
            unsafe {
                libc::recv(
                    peer.as_raw_fd(),
                    byte.as_mut_ptr().cast(),
                    1,
                    libc::MSG_DONTWAIT,
                )
            },
            -1
        );
        assert_eq!(
            std::io::Error::last_os_error().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn cancelled_dispatch_before_send_is_an_exact_refusal() {
        for route in [DeliveryRoute::Background, DeliveryRoute::Foreground] {
            let (mut client, peer) = test_connection();
            let (guard, cancellation) = ActionCancellation::invocation();
            client.cancellation = cancellation;
            drop(guard);
            let error = dispatch(&client, "CLICK synthetic", false, None, route).unwrap_err();
            assert!(error.is::<ActionCancelled>());
            assert!(!error.is::<DispatchUnknown>());
            let mut byte = [0u8];
            assert_eq!(
                unsafe {
                    libc::recv(
                        peer.as_raw_fd(),
                        byte.as_mut_ptr().cast(),
                        byte.len(),
                        libc::MSG_DONTWAIT,
                    )
                },
                -1
            );
            assert_eq!(
                std::io::Error::last_os_error().kind(),
                std::io::ErrorKind::WouldBlock
            );
        }
    }

    #[test]
    fn cancelled_dispatch_after_send_preserves_unknown_progress() {
        for route in [DeliveryRoute::Background, DeliveryRoute::Foreground] {
            for is_drag in [false, true] {
                let (mut client, peer) = test_connection();
                let (guard, cancellation) = ActionCancellation::invocation();
                client.cancellation = cancellation;
                let (started, acknowledged) = tokio::sync::oneshot::channel();
                let (finished, done) = std::sync::mpsc::channel();
                let packet = if is_drag {
                    "DRAG synthetic"
                } else {
                    "CLICK synthetic"
                };
                let server = std::thread::spawn(move || {
                    assert_eq!(read_packet(&peer), packet);
                    if is_drag {
                        peer.send(br#"{"ok":true,"phase":"started"}"#).unwrap();
                        acknowledged.blocking_recv().unwrap();
                    }
                    drop(guard);
                    // Keep the peer open until dispatch returns so cancellation,
                    // rather than EOF, determines the result.
                    done.recv_timeout(TIMEOUT).unwrap();
                    let mut byte = [0u8];
                    assert_eq!(
                        unsafe {
                            libc::recv(
                                peer.as_raw_fd(),
                                byte.as_mut_ptr().cast(),
                                byte.len(),
                                libc::MSG_DONTWAIT,
                            )
                        },
                        -1
                    );
                    assert_eq!(
                        std::io::Error::last_os_error().kind(),
                        std::io::ErrorKind::WouldBlock
                    );
                });
                let error = dispatch(&client, packet, is_drag, Some(started), route).unwrap_err();
                let unknown = error.downcast_ref::<DispatchUnknown>().unwrap();
                assert_eq!(unknown.acknowledged_phases, u32::from(is_drag));
                assert_eq!(unknown.detail, ActionCancelled.to_string());
                assert!(!error.is::<ActionCancelled>());
                finished.send(()).unwrap();
                server.join().unwrap();
            }
        }
    }

    #[test]
    fn interrupted_drag_preserves_acknowledged_progress_and_never_replays() {
        for final_reply in [
            Some(json!({"ok":false,"code":"cancelled","detail":"cancelled"})),
            None,
            Some(json!({"ok":true,"effect":"invalid"})),
        ] {
            let (client, peer) = test_connection();
            let expected_cancel = final_reply
                .as_ref()
                .is_some_and(|value| value["ok"] == false);
            let server = std::thread::spawn(move || {
                assert_eq!(read_packet(&peer), "DRAG synthetic");
                peer.send(br#"{"ok":true,"phase":"started"}"#).unwrap();
                if let Some(reply) = final_reply {
                    peer.send(reply.to_string().as_bytes()).unwrap();
                }
            });
            let (started, acknowledged) = tokio::sync::oneshot::channel();
            let result = dispatch(
                &client,
                "DRAG synthetic",
                true,
                Some(started),
                DeliveryRoute::Background,
            );
            assert!(acknowledged.blocking_recv().is_ok());
            if expected_cancel {
                let reply = result.unwrap();
                assert_eq!(reply["effect"], "partial");
                assert_eq!(
                    reply["delivery"],
                    json!({"mode":"background","delivered_count":1})
                );
            } else {
                assert_eq!(
                    result
                        .unwrap_err()
                        .downcast_ref::<DispatchUnknown>()
                        .unwrap()
                        .acknowledged_phases,
                    1
                );
            }
            server.join().unwrap();
        }
    }

    #[test]
    fn missing_initial_action_reply_cannot_claim_acknowledged_progress() {
        let (client, peer) = test_connection();
        let server = std::thread::spawn(move || {
            assert_eq!(read_packet(&peer), "CLICK synthetic");
        });
        let result = dispatch(
            &client,
            "CLICK synthetic",
            false,
            None,
            DeliveryRoute::Background,
        )
        .unwrap_err();
        assert_eq!(
            result
                .downcast_ref::<DispatchUnknown>()
                .unwrap()
                .acknowledged_phases,
            0
        );
        server.join().unwrap();
    }

    #[test]
    fn production_handshake_has_no_signer_and_claims_exact_lane() {
        let (mut client, peer) = test_connection();
        client.protocol = InputProtocol::Production;
        client.challenge.clear();
        let server = std::thread::spawn(move || {
            assert_eq!(read_packet(&peer), "HELLO");
            peer.send(
                json!({"ok":true,"protocol":3,"epoch":TOKEN})
                    .to_string()
                    .as_bytes(),
            )
            .unwrap();
            assert_eq!(read_packet(&peer), "CLAIM");
            peer.send(br#"{"ok":true,"lane":1}"#).unwrap();
        });
        assert!(client.handshake(1).unwrap());
        server.join().unwrap();
        assert_eq!(client.lane, Some(1));
        assert!(client.challenge.is_empty());
    }

    #[test]
    fn production_refuses_experiment_and_unexpected_signer_without_claiming() {
        for hello in [
            hello_reply(),
            json!({"ok":true,"protocol":3,"epoch":TOKEN,"challenge":TOKEN}),
        ] {
            let (mut client, peer) = test_connection();
            client.protocol = InputProtocol::Production;
            let server = std::thread::spawn(move || {
                assert_eq!(read_packet(&peer), "HELLO");
                peer.send(hello.to_string().as_bytes()).unwrap();
                let mut bytes = [0u8; MAX_PACKET];
                // Closing after the refused HELLO must be the next event:
                // no CLAIM, TARGET, APPROVE, or input packet is sent.
                let count = unsafe {
                    libc::recv(peer.as_raw_fd(), bytes.as_mut_ptr().cast(), bytes.len(), 0)
                };
                assert_eq!(count, 0);
            });
            assert!(client.handshake(0).is_err());
            assert!(client.lane.is_none());
            drop(client);
            server.join().unwrap();
        }
    }

    #[test]
    fn production_targets_bind_one_exact_operation_and_use_distinct_endpoints() {
        let (mut client, _peer) = test_connection();
        client.protocol = InputProtocol::Production;
        for (action, capability) in [
            (
                Action::Click {
                    x: 1.0,
                    y: 2.0,
                    button: 1,
                    count: 1,
                },
                1,
            ),
            (
                Action::Key {
                    key: "a".into(),
                    modifiers: vec![],
                },
                2,
            ),
            (
                Action::Scroll {
                    point: None,
                    direction: "up".into(),
                    amount: 1,
                },
                4,
            ),
            (
                Action::Drag {
                    from: (1.0, 2.0),
                    to: (3.0, 4.0),
                    duration_ms: 100,
                },
                8,
            ),
        ] {
            for (route, command) in [
                (DeliveryRoute::Background, "TARGET"),
                (DeliveryRoute::Foreground, "FOREGROUND_TARGET"),
            ] {
                assert_eq!(
                    client.target_packet_routed(&action, route),
                    format!("{command} 1 1 {capability}")
                );
            }
        }
        for lane in 0..MAX_LANES {
            assert_ne!(
                InputProtocol::Production.socket_name(lane).unwrap(),
                InputProtocol::Experiment.socket_name(lane).unwrap()
            );
        }
        assert!(InputProtocol::Production.socket_name(MAX_LANES).is_err());
    }

    // A compositor-side pool, deliberately independent of Driver's CLIENTS.
    // Retaining the peer models a reservation until the claimant disconnects.
    fn fake_claim(
        lane: usize,
        pool: &Arc<Mutex<[Option<socket2::Socket>; MAX_LANES]>>,
    ) -> Result<Option<Client>> {
        let (mut client, peer) = test_connection();
        let pool = pool.clone();
        let server = std::thread::spawn(move || {
            assert_eq!(read_packet(&peer), "HELLO");
            peer.send(hello_reply().to_string().as_bytes()).unwrap();
            assert_eq!(read_packet(&peer), "CLAIM");
            let mut pool = pool.lock().unwrap();
            if let Some(occupied) = pool[lane].as_ref() {
                let mut byte = [0u8];
                let count = unsafe {
                    libc::recv(
                        occupied.as_raw_fd(),
                        byte.as_mut_ptr().cast(),
                        1,
                        libc::MSG_DONTWAIT,
                    )
                };
                if count == 0 {
                    pool[lane] = None;
                } else {
                    assert_eq!(count, -1);
                    assert_eq!(
                        std::io::Error::last_os_error().kind(),
                        std::io::ErrorKind::WouldBlock
                    );
                }
            }
            if pool[lane].is_some() {
                peer.send(br#"{"ok":false,"code":"lane_busy","detail":"lane_busy"}"#)
                    .unwrap();
            } else {
                peer.send(json!({"ok":true,"lane":lane}).to_string().as_bytes())
                    .unwrap();
                pool[lane] = Some(peer);
            }
        });
        let result = client.handshake(lane);
        server.join().unwrap();
        result.map(|claimed| claimed.then_some(client))
    }

    #[test]
    fn independent_claimants_use_compositor_reservations_and_disconnect_reuses_lane() {
        let pool = Arc::new(Mutex::new([None, None]));
        let mut attempts = Vec::new();
        let a = claim_available(|lane| {
            attempts.push(lane);
            fake_claim(lane, &pool)
        })
        .unwrap();
        assert_eq!(a.lane, Some(0));
        assert_eq!(attempts, [0]);
        attempts.clear();
        let b = claim_available(|lane| {
            attempts.push(lane);
            fake_claim(lane, &pool)
        })
        .unwrap();
        assert_eq!(b.lane, Some(1));
        assert_eq!(attempts, [0, 1]);
        attempts.clear();
        assert!(claim_available(|lane| {
            attempts.push(lane);
            fake_claim(lane, &pool)
        })
        .err()
        .unwrap()
        .is::<LaneBusy>());
        assert_eq!(attempts, [0, 1]);
        drop(a);
        let c = claim_available(|lane| fake_claim(lane, &pool)).unwrap();
        assert_eq!(c.lane, Some(0));
        assert_eq!(b.lane, Some(1));
        drop(b);
        let d = claim_available(|lane| fake_claim(lane, &pool)).unwrap();
        assert_eq!(d.lane, Some(1));
    }

    #[test]
    fn malformed_or_unexpected_handshake_never_tries_another_lane() {
        let cases = [
            (
                json!({"ok":true,"protocol":1,"epoch":TOKEN,"challenge":TOKEN}),
                None,
            ),
            (
                json!({"ok":true,"protocol":0,"epoch":"bad","challenge":TOKEN}),
                None,
            ),
            (
                json!({"ok":false,"code":"lane_busy","detail":"lane_busy"}),
                None,
            ),
            (hello_reply(), Some(json!({"ok":true}))),
            (hello_reply(), Some(json!({"ok":true,"lane":1}))),
            (hello_reply(), Some(json!({"ok":true,"lane":2}))),
            (hello_reply(), Some(json!({"ok":true,"lane":"0"}))),
            (hello_reply(), Some(json!({"ok":false,"code":"lane_busy"}))),
            (
                hello_reply(),
                Some(json!({"ok":false,"code":"lane_busy","detail":"unknown"})),
            ),
            (
                hello_reply(),
                Some(json!({"ok":false,"code":"stopped","detail":"stopped"})),
            ),
        ];
        for (hello, claim) in cases {
            let mut attempts = Vec::new();
            assert!(claim_available(|lane| {
                attempts.push(lane);
                let (mut client, peer) = test_connection();
                let hello = hello.clone();
                let claim = claim.clone();
                let server = std::thread::spawn(move || {
                    assert_eq!(read_packet(&peer), "HELLO");
                    peer.send(hello.to_string().as_bytes()).unwrap();
                    if let Some(claim) = claim {
                        assert_eq!(read_packet(&peer), "CLAIM");
                        peer.send(claim.to_string().as_bytes()).unwrap();
                    }
                });
                let result = client.handshake(lane);
                server.join().unwrap();
                assert!(client.lane.is_none());
                result.map(|claimed| claimed.then_some(client))
            })
            .is_err());
            assert_eq!(attempts, [0]);
        }
    }

    #[test]
    fn unknown_claim_outcome_and_connection_errors_never_try_another_lane() {
        for reply in [None, Some("not-json")] {
            let mut attempts = Vec::new();
            assert!(claim_available(|lane| {
                attempts.push(lane);
                let (mut client, peer) = test_connection();
                let server = std::thread::spawn(move || {
                    assert_eq!(read_packet(&peer), "HELLO");
                    peer.send(hello_reply().to_string().as_bytes()).unwrap();
                    assert_eq!(read_packet(&peer), "CLAIM");
                    if let Some(reply) = reply {
                        peer.send(reply.as_bytes()).unwrap();
                    }
                    // The claim may have succeeded before connection loss.
                });
                let result = client.handshake(lane);
                server.join().unwrap();
                result.map(|claimed| claimed.then_some(client))
            })
            .is_err());
            assert_eq!(attempts, [0]);
        }
        let mut attempts = Vec::new();
        assert!(claim_available(|lane| {
            attempts.push(lane);
            bail!("connection unavailable")
        })
        .is_err());
        assert_eq!(attempts, [0]);
    }

    #[test]
    fn pending_termination_interrupts_receive_before_cleanup_barrier() {
        use cua_driver_core::session::{self, SessionClientKind, SessionTransport};
        let owner = "input-cancellation-owner";
        let sid = "input-cancellation-runtime-id";
        let guard = session::begin_session_dispatch(
            sid,
            None,
            owner,
            true,
            SessionTransport::McpStdio,
            SessionClientKind::Mcp,
        )
        .unwrap();
        let (mut client, peer) = test_connection();
        client.owner = sid.into();
        let terminator = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            assert!(session::end_session_for_owner(sid, owner));
        });
        let start = Instant::now();
        assert!(client
            .receive(start + TIMEOUT)
            .unwrap_err()
            .to_string()
            .contains("session ending"));
        assert!(start.elapsed() < Duration::from_millis(750));
        terminator.join().unwrap();
        assert!(
            !session::is_session_ended(sid),
            "cleanup still waits for the guard"
        );
        drop(client); // execute_with_started drops exactly this connection on error.
        let mut byte = [0u8];
        assert_eq!(
            unsafe { libc::recv(peer.as_raw_fd(), byte.as_mut_ptr().cast(), 1, 0) },
            0
        );
        let (other, other_peer) = test_connection();
        other_peer.send(br#"{"ok":true}"#).unwrap();
        assert_eq!(other.receive(Instant::now() + TIMEOUT).unwrap()["ok"], true);
        drop(guard);
        assert!(session::is_session_ended(sid));
    }

    #[test]
    fn terminated_session_never_sends_even_when_socket_is_ready() {
        let (mut client, peer) = test_connection();
        client.owner = "input-terminated-runtime-id".into();
        cua_driver_core::session::end_session(&client.owner);
        assert!(client
            .request("HELLO")
            .unwrap_err()
            .to_string()
            .contains("session ending"));
        let mut byte = [0u8];
        assert_eq!(
            unsafe {
                libc::recv(
                    peer.as_raw_fd(),
                    byte.as_mut_ptr().cast(),
                    1,
                    libc::MSG_DONTWAIT,
                )
            },
            -1
        );
        assert_eq!(
            std::io::Error::last_os_error().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn pending_refusal_keeps_seqpacket_connection_usable() {
        let (client, peer) = test_connection();
        let server = std::thread::spawn(move || {
            for _ in 0..2 {
                let mut packet = [0u8; 64];
                assert!(
                    unsafe {
                        libc::recv(
                            peer.as_raw_fd(),
                            packet.as_mut_ptr().cast(),
                            packet.len(),
                            0,
                        )
                    } > 0
                );
                peer.send(br#"{"ok":false,"code":"permission_required","detail":"pending"}"#)
                    .unwrap();
            }
        });
        for _ in 0..2 {
            assert_eq!(
                client.request("HELLO").unwrap()["code"],
                "permission_required"
            );
        }
        server.join().unwrap();
    }

    #[test]
    fn oversized_seqpacket_reply_refuses_without_truncation() {
        let (client, peer) = test_connection();
        let server = std::thread::spawn(move || {
            let mut packet = [0u8; 64];
            assert!(
                unsafe {
                    libc::recv(
                        peer.as_raw_fd(),
                        packet.as_mut_ptr().cast(),
                        packet.len(),
                        0,
                    )
                } > 0
            );
            peer.send(&vec![b' '; MAX_PACKET + 1]).unwrap();
        });
        assert!(client
            .request("HELLO")
            .unwrap_err()
            .to_string()
            .contains("oversized"));
        server.join().unwrap();
    }
}
