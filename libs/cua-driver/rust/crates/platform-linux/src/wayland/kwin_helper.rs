// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Trusted KWin window identity adapter.
//!
//! The optional in-process KWin effect exposes stable window tokens, process
//! identity, geometry, active/minimized state, and stacking metadata over
//! D-Bus. It exposes no activation or input injection methods.
//!
//! KWin's portal/libei input path is focus-bound: libei delivers to whichever
//! surface is focused when KWin processes the event, so a focus check followed
//! by input has a TOCTOU race. Protocol 2 closes it with an input gate: an
//! input filter inside KWin that lets this driver's own libei events reach one
//! exact window and holds back any that would reach another, decided per
//! event on KWin's main thread (see [`super::kwin_gate`]). [`available`]
//! reports whether that gate is present. Protocol 1 helpers still serve window
//! discovery.

use std::collections::HashSet;
use std::process::Command;
use std::time::Duration;

use super::compositor_peer::{current_uid, parse_first_u32, parse_quoted_string};
use crate::session_bus::Signals;
use crate::x11::WindowInfo;

const DEST: &str = "org.cua.KWinTarget";
const KWIN_DEST: &str = "org.kde.KWin";
const PATH: &str = "/org/cua/KWinTarget";
const IFACE: &str = "org.cua.KWinTarget";
const DBUS_DEST: &str = "org.freedesktop.DBus";
const DBUS_PATH: &str = "/org/freedesktop/DBus";
const DBUS_IFACE: &str = "org.freedesktop.DBus";
/// The newest helper protocol this driver speaks.
pub const PROTOCOL_VERSION: u32 = 2;
/// The first protocol with the input gate.
pub const GATE_PROTOCOL_VERSION: u32 = 2;
const CALL_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct KwinWindow {
    pub token: u64,
    pub pid: u32,
    pub title: String,
    pub app_name: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub active: bool,
    pub minimized: bool,
    pub stacking: usize,
}

/// Whether KWin offers the input gate that binds this driver's libei input to
/// one exact window. A protocol 1 helper serves discovery only.
pub fn available() -> bool {
    gate_owner().is_some()
}

/// The trusted helper's bus name when it has the input gate.
pub(crate) fn gate_owner() -> Option<String> {
    helper_owner_from(GATE_PROTOCOL_VERSION)
}

/// The index of the keyboard layout KWin has active, or `None` when this isn't
/// KWin or it doesn't answer. KWin before 6.8 doesn't tell libei clients.
pub fn active_layout() -> Option<u32> {
    let reply = gdbus_call_to(
        "org.kde.keyboard",
        "/Layouts",
        "org.kde.KeyboardLayouts.getLayout",
        &[],
    )?;
    parse_first_u32(&reply)
}

fn window_infos_from_kwin(windows: Vec<KwinWindow>) -> Vec<WindowInfo> {
    windows
        .into_iter()
        .map(|window| WindowInfo {
            xid: window.token,
            pid: Some(window.pid),
            app_name: window.app_name,
            title: window.title,
            is_on_screen: !window.minimized && window.width > 0 && window.height > 0,
            z_index: Some(window.stacking),
            x: window.x,
            y: window.y,
            width: window.width,
            height: window.height,
        })
        .collect()
}

/// Fallible KWin window enumeration via the verified target helper effect.
///
/// Returns `Ok(None)` when the helper has not been observed on this session.
/// Returns `Err` when a verified helper is owned and `GetWindows` fails, or
/// when a previously verified helper becomes unreachable.
pub fn list_window_infos_checked() -> anyhow::Result<Option<Vec<WindowInfo>>> {
    let Some(owner) = helper_owner() else {
        if super::compositor_peer::session().kwin_helper {
            anyhow::bail!("KWin helper became unavailable");
        }
        return Ok(None);
    };
    super::compositor_peer::session().kwin_helper = true;
    let windows = snapshot_for_owner(&owner)
        .ok_or_else(|| anyhow::anyhow!("KWin helper GetWindows call failed"))?;
    Ok(Some(window_infos_from_kwin(windows)))
}

pub fn list_windows() -> Option<Vec<KwinWindow>> {
    snapshot_for_owner(&helper_owner()?)
}

pub fn list_window_infos() -> Option<Vec<WindowInfo>> {
    list_window_infos_checked().ok().flatten()
}

fn helper_owner() -> Option<String> {
    helper_owner_from(1)
}

/// The helper's bus name, when KWin itself owns it and it speaks a protocol
/// from `oldest` up to [`PROTOCOL_VERSION`].
fn helper_owner_from(oldest: u32) -> Option<String> {
    let (owner, version) = loaded()?;
    (oldest..=PROTOCOL_VERSION)
        .contains(&version)
        .then_some(owner)
}

/// The bus name and protocol of the helper KWin itself has loaded.
fn loaded() -> Option<(String, u32)> {
    let owner = parse_quoted_string(&dbus_call("GetNameOwner", &[DEST.to_owned()])?)?;
    if !owner.starts_with(':') {
        return None;
    }

    let scalar = |method: &str| parse_first_u32(&dbus_call(method, std::slice::from_ref(&owner))?);
    let pid = scalar("GetConnectionUnixProcessID")?;
    let uid = scalar("GetConnectionUnixUser")?;
    if uid != current_uid() || !is_trusted_kwin(pid, &owner) {
        return None;
    }

    let version = format!("{IFACE}.GetVersion");
    let version = parse_first_u32(&gdbus_call_to(&owner, PATH, &version, &[])?)?;
    Some((owner, version))
}

/// KWin's name for the helper, as an effect and in `kwinrc`.
const EFFECT: &str = "cua_kwin_target_helper";
const EFFECTS_PATH: &str = "/Effects";
const EFFECTS_IFACE: &str = "org.kde.kwin.Effects";
/// How long KWin gets to bring a loaded helper onto the bus.
const START_TIMEOUT: Duration = Duration::from_secs(3);
/// Pause between two looks when the bus cannot announce the helper.
const START_RETRY: Duration = Duration::from_millis(100);

/// Load the helper into the running KWin and have KWin start it with every
/// session. Does nothing when KWin has no such effect installed.
/// [`status_line`] tells what came of it.
pub(crate) fn turn_on() {
    if installed() != Some(true) {
        return;
    }
    write_autostart(true);
    if loaded().is_none() {
        // Watched from before the request, so the start cannot be missed.
        let mut changes = crate::session_bus::owner_changes(DEST, CALL_TIMEOUT).ok();
        effects_call("loadEffect");
        cua_driver_core::pacing::await_until(
            START_TIMEOUT,
            |left| Signals::pause_blocking(&mut changes, START_RETRY, left),
            loaded,
        );
    }
}

/// Unload the helper and stop KWin from starting it. Refused, with nothing
/// changed, while an input gate is armed: unloading removes the gate's filter,
/// and the rest of that action's input would reach whatever window has focus.
pub(crate) fn turn_off() -> anyhow::Result<()> {
    match loaded() {
        Some((owner, version)) if version >= GATE_PROTOCOL_VERSION => unload_closed(owner),
        loaded => {
            clear_autostart();
            if loaded.is_some() {
                effects_call("unloadEffect");
            }
            Ok(())
        }
    }
}

fn clear_autostart() {
    if autostarts() {
        write_autostart(false);
    }
}

/// [`turn_off`] for a helper with the input gate. `CloseInput` holds new gates
/// off on this connection until the unload, and lifts when it closes.
fn unload_closed(owner: String) -> anyhow::Result<()> {
    crate::session_bus::run(async {
        let unload = async {
            let connection = zbus::Connection::session().await?;
            let helper = zbus::Proxy::new(&connection, owner.as_str(), PATH, IFACE).await?;
            let raw: String = helper.call("CloseInput", &()).await?;
            parse_close(&raw)?;
            clear_autostart();
            // The helper shares KWin's bus connection, so its owner is
            // the KWin that granted the close, not a replacement.
            let effects =
                zbus::Proxy::new(&connection, owner.as_str(), EFFECTS_PATH, EFFECTS_IFACE).await?;
            effects.call::<_, _, ()>("unloadEffect", &(EFFECT,)).await?;
            anyhow::Ok(())
        };
        tokio::time::timeout(CALL_TIMEOUT * 2, unload)
            .await
            .map_err(|_| anyhow::anyhow!("KWin did not answer while unloading the helper"))?
    })
}

/// The helper's line in `cua-driver kwin-capture status`, or `None` when KWin
/// doesn't answer.
pub(crate) fn status_line() -> Option<String> {
    let installed = installed()?;
    Some(describe(
        installed,
        loaded().map(|(_, version)| version),
        autostarts(),
    ))
}

fn describe(installed: bool, protocol: Option<u32>, autostarts: bool) -> String {
    let state = match (protocol, installed) {
        (Some(version), _) if version < GATE_PROTOCOL_VERSION => format!(
            "loaded with protocol {version}; foreground input needs protocol \
             {GATE_PROTOCOL_VERSION}: build and install the current helper"
        ),
        (Some(version), _) if autostarts => {
            format!("loaded (protocol {version}), starts with KWin")
        }
        (Some(version), _) => format!(
            "loaded (protocol {version}) until KWin restarts; run `cua-driver kwin-capture \
             on` to start it with KWin"
        ),
        (None, true) => "installed but not loaded; run `cua-driver kwin-capture on`. If it \
                         stays unloaded, it was built for another KWin version: build and \
                         install it again"
            .to_owned(),
        (None, false) => "not installed; foreground input to KWin windows needs it (see \
                          libs/cua-driver/kwin-target-helper)"
            .to_owned(),
    };
    format!("kwin helper: {state}")
}

/// Whether KWin has the helper among the effects it can load, or `None` when
/// KWin doesn't answer.
fn installed() -> Option<bool> {
    let effects = gdbus_call_to(
        KWIN_DEST,
        EFFECTS_PATH,
        "org.freedesktop.DBus.Properties.Get",
        &[EFFECTS_IFACE.to_owned(), "listOfEffects".to_owned()],
    )?;
    Some(effects.contains(&format!("'{EFFECT}'")))
}

fn effects_call(method: &str) {
    gdbus_call_to(
        KWIN_DEST,
        EFFECTS_PATH,
        &format!("{EFFECTS_IFACE}.{method}"),
        &[EFFECT.to_owned()],
    );
}

/// Set or clear the `kwinrc` entry that makes KWin load the helper when it
/// starts. `kwriteconfig6` is KDE's own writer, so KWin's file stays intact.
fn write_autostart(on: bool) {
    let mut command = Command::new("kwriteconfig6");
    command.args(["--file", "kwinrc", "--group", "Plugins", "--key"]);
    command.arg(format!("{EFFECT}Enabled"));
    if on {
        command.args(["--type", "bool", "true"]);
    } else {
        command.arg("--delete");
    }
    let _ = crate::child_stdio::silent(&mut command).status();
}

/// Whether `kwinrc` tells KWin to load the helper when it starts.
fn autostarts() -> bool {
    super::xdg_home("XDG_CONFIG_HOME", ".config")
        .and_then(|dir| std::fs::read_to_string(dir.join("kwinrc")).ok())
        .is_some_and(|text| autostart_set(&text))
}

fn autostart_set(kwinrc: &str) -> bool {
    let key = format!("{EFFECT}Enabled");
    let mut in_plugins = false;
    kwinrc.lines().map(str::trim).any(|line| {
        if line.starts_with('[') {
            in_plugins = line == "[Plugins]";
            return false;
        }
        in_plugins
            && line
                .split_once('=')
                .is_some_and(|(name, value)| name.trim() == key && value.trim() == "true")
    })
}

fn snapshot_for_owner(owner: &str) -> Option<Vec<KwinWindow>> {
    crate::session_bus::run(async {
        let connection = tokio::time::timeout(CALL_TIMEOUT, zbus::Connection::session()).await??;
        let proxy = tokio::time::timeout(
            CALL_TIMEOUT,
            zbus::Proxy::new(&connection, owner, PATH, IFACE),
        )
        .await??;
        for attempt in 0..3 {
            if let Ok(Ok(raw)) =
                tokio::time::timeout(CALL_TIMEOUT, proxy.call::<_, _, String>("GetWindows", &()))
                    .await
            {
                if let Some(snapshot) = parse_snapshot(&raw) {
                    return Ok(snapshot);
                }
            }
            if attempt < 2 {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
        anyhow::bail!("KWin helper GetWindows call failed")
    })
    .ok()
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Deserialize)]
pub(crate) struct Focus {
    /// KWin still has the window.
    pub known: bool,
    /// The keyboard focus is the window or one of its transients.
    pub keyboard: bool,
    /// The pointer focus is the window or one of its transients.
    pub pointer: bool,
    /// Whether KWin currently marks the window itself active, when reported
    /// (earlier compiled protocol-2 helpers omit `"active"`).
    #[serde(default)]
    pub active: Option<bool>,
}

impl Focus {
    pub(crate) fn into_compositor_focus(self) -> crate::kwin_input_ready::CompositorFocus {
        crate::kwin_input_ready::CompositorFocus {
            known: self.known,
            keyboard: self.keyboard,
            active: self.active,
        }
    }
}

fn parse_focus(raw: &str) -> anyhow::Result<Focus> {
    serde_json::from_str(raw).map_err(|error| anyhow::anyhow!("KWin helper focus reply: {error}"))
}

/// The KWin internal id of the active window, if any.
pub(crate) fn active_uuid(owner: &str) -> anyhow::Result<Option<String>> {
    crate::session_bus::run(async {
        let request = async {
            let connection = zbus::Connection::session().await?;
            let proxy = zbus::Proxy::new(&connection, owner, PATH, IFACE).await?;
            let raw: String = proxy.call("GetWindows", &()).await?;
            anyhow::Ok(parse_active_uuid(&raw))
        };
        tokio::time::timeout(CALL_TIMEOUT, request)
            .await
            .map_err(|_| anyhow::anyhow!("timed out after {CALL_TIMEOUT:?}"))?
    })
    .map_err(|error| anyhow::anyhow!("KWin helper GetWindows: {error:#}"))
}

fn parse_active_uuid(raw: &str) -> Option<String> {
    let windows: Vec<serde_json::Value> = serde_json::from_str(raw).ok()?;
    windows
        .iter()
        .find(|window| window.get("active").and_then(serde_json::Value::as_bool) == Some(true))?
        .get("uuid")?
        .as_str()
        .map(str::to_owned)
}

/// How many of the driver's events an armed gate let through and held back.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Deserialize)]
pub(crate) struct GateCounts {
    pub passed: u64,
    pub dropped: u64,
}

enum GateCommand {
    Focus {
        uuid: String,
        timeout: Duration,
        reply: std::sync::mpsc::Sender<anyhow::Result<Focus>>,
    },
    Counts {
        timeout: Duration,
        reply: std::sync::mpsc::Sender<anyhow::Result<GateCounts>>,
    },
    Disarm {
        expected: u64,
        drain_budget: Duration,
    },
}

/// Reusable handle that runs `GetFocus` and `GetInputGate` over an armed
/// [`InputGate`]'s existing D-Bus connection without spawning a thread per
/// poll.
#[derive(Clone)]
pub(crate) struct GateHandle {
    commands: tokio::sync::mpsc::UnboundedSender<GateCommand>,
}

impl GateHandle {
    pub(crate) fn focus(&self, uuid: &str, timeout: Duration) -> anyhow::Result<Focus> {
        let uuid = uuid.to_owned();
        self.ask("GetFocus", timeout, |timeout, reply| GateCommand::Focus {
            uuid,
            timeout,
            reply,
        })
    }

    pub(crate) fn counts(&self, timeout: Duration) -> anyhow::Result<GateCounts> {
        self.ask("GetInputGate", timeout, |timeout, reply| {
            GateCommand::Counts { timeout, reply }
        })
    }

    /// Have the gate's worker run `method`, which gets at most `timeout`.
    fn ask<T>(
        &self,
        method: &str,
        timeout: Duration,
        command: impl FnOnce(Duration, std::sync::mpsc::Sender<anyhow::Result<T>>) -> GateCommand,
    ) -> anyhow::Result<T> {
        let timeout = timeout.min(CALL_TIMEOUT);
        if timeout.is_zero() {
            return Err(unanswered(method));
        }
        let (reply, answer) = std::sync::mpsc::channel();
        self.commands
            .send(command(timeout, reply))
            .map_err(|_| anyhow::anyhow!("the KWin input gate worker exited"))?;
        answer
            .recv_timeout(timeout.saturating_add(CALL_TIMEOUT))
            .map_err(|_| unanswered(method))?
    }
}

fn unanswered(method: &str) -> anyhow::Error {
    anyhow::anyhow!("the KWin helper did not answer {method}")
}

/// The answer of `call`, a helper `method`, within `timeout`.
async fn answered<T>(
    method: &str,
    timeout: Duration,
    call: impl std::future::Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<T> {
    tokio::time::timeout(timeout, call)
        .await
        .unwrap_or_else(|_| Err(unanswered(method)))
}

async fn query_counts(
    proxy: &zbus::Proxy<'_>,
    id: u64,
    timeout: Duration,
) -> anyhow::Result<GateCounts> {
    let call = async {
        let raw: String = proxy.call("GetInputGate", &(id,)).await?;
        parse_counts(&raw)
    };
    answered("GetInputGate", timeout.min(CALL_TIMEOUT), call).await
}

async fn drain_counts(proxy: &zbus::Proxy<'_>, id: u64, expected: u64, budget: Duration) {
    let deadline = tokio::time::Instant::now() + budget;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match query_counts(proxy, id, remaining).await {
            Ok(counts)
                if crate::kwin_input_ready::gate_settled(
                    counts.passed,
                    counts.dropped,
                    expected,
                ) =>
            {
                break;
            }
            Ok(_) => {}
            Err(_) => break,
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            break;
        }
        tokio::time::sleep(crate::kwin_input_ready::FOCUS_POLL_INTERVAL.min(deadline - now)).await;
    }
}

/// An armed KWin input gate. KWin keeps it armed until [`InputGate::disarm`]
/// or until this connection closes, so a driver that dies mid-action leaves
/// nothing armed.
pub(crate) struct InputGate {
    commands: Option<tokio::sync::mpsc::UnboundedSender<GateCommand>>,
    report: std::sync::mpsc::Receiver<anyhow::Result<GateCounts>>,
}

impl InputGate {
    /// Hold back the libei events of `client` that would reach any window but
    /// the one with KWin internal id `uuid`.
    pub(crate) fn arm(owner: &str, uuid: &str, client: &str) -> anyhow::Result<Self> {
        let (armed_tx, armed_rx) = std::sync::mpsc::channel();
        let (report_tx, report) = std::sync::mpsc::channel();
        let (commands, mut command_rx) = tokio::sync::mpsc::unbounded_channel::<GateCommand>();
        let (owner, uuid, client) = (owner.to_owned(), uuid.to_owned(), client.to_owned());
        crate::session_bus::runtime().spawn(async move {
            let armed = async {
                let connection = zbus::Connection::session().await?;
                let proxy = zbus::Proxy::new(&connection, owner.as_str(), PATH, IFACE).await?;
                let raw: String = proxy.call("ArmInput", &(uuid, client)).await?;
                let id = parse_arm(&raw)?;
                anyhow::Ok((connection, proxy, id))
            };
            let (connection, proxy, id) = match answered("ArmInput", CALL_TIMEOUT, armed).await {
                Ok(armed) => armed,
                Err(error) => {
                    let _ = armed_tx.send(Err(error));
                    return;
                }
            };
            if armed_tx.send(Ok(())).is_err() {
                // The caller gave up waiting: closing the connection
                // disarms the gate.
                return;
            }
            while let Some(command) = command_rx.recv().await {
                match command {
                    GateCommand::Focus {
                        uuid,
                        timeout,
                        reply,
                    } => {
                        let call = async {
                            let raw: String = proxy.call("GetFocus", &(uuid,)).await?;
                            parse_focus(&raw)
                        };
                        let _ = reply.send(answered("GetFocus", timeout, call).await);
                    }
                    GateCommand::Counts { timeout, reply } => {
                        let _ = reply.send(query_counts(&proxy, id, timeout).await);
                    }
                    GateCommand::Disarm {
                        expected,
                        drain_budget,
                    } => {
                        if expected > 0 && !drain_budget.is_zero() {
                            drain_counts(&proxy, id, expected, drain_budget).await;
                        }
                        break;
                    }
                }
            }
            let disarmed = async {
                let raw: String = proxy.call("DisarmInput", &(id,)).await?;
                parse_counts(&raw)
            };
            let _ = report_tx.send(answered("DisarmInput", CALL_TIMEOUT, disarmed).await);
            drop(connection);
        });
        armed_rx
            .recv_timeout(CALL_TIMEOUT * 2)
            .map_err(|_| unanswered("ArmInput"))??;
        Ok(Self {
            commands: Some(commands),
            report,
        })
    }

    pub(crate) fn handle(&self) -> Option<GateHandle> {
        self.commands
            .clone()
            .map(|commands| GateHandle { commands })
    }

    /// Stop gating immediately and report what the gate did.
    pub(crate) fn disarm(self) -> anyhow::Result<GateCounts> {
        self.disarm_after(0, Duration::ZERO)
    }

    /// Optionally wait up to `drain_budget` for `GetInputGate` to observe
    /// `expected` events (or a drop), then stop gating and report counts.
    pub(crate) fn disarm_after(
        mut self,
        expected: u64,
        drain_budget: Duration,
    ) -> anyhow::Result<GateCounts> {
        if let Some(commands) = self.commands.take() {
            let _ = commands.send(GateCommand::Disarm {
                expected,
                drain_budget,
            });
        }
        self.report
            .recv_timeout(drain_budget.saturating_add(CALL_TIMEOUT * 2))
            .map_err(|_| unanswered("DisarmInput"))?
    }
}

impl Drop for InputGate {
    fn drop(&mut self) {
        // Unwinding past an armed gate still disarms it.
        if let Some(commands) = self.commands.take() {
            let _ = commands.send(GateCommand::Disarm {
                expected: 0,
                drain_budget: Duration::ZERO,
            });
        }
    }
}

/// The helper's JSON reply, or its refusal behind `refused`.
fn parse_reply(raw: &str, refused: &str) -> anyhow::Result<serde_json::Value> {
    let reply: serde_json::Value = serde_json::from_str(raw)?;
    match reply.get("error").and_then(serde_json::Value::as_str) {
        Some(error) => anyhow::bail!("{refused}: {error}"),
        None => Ok(reply),
    }
}

fn parse_arm(raw: &str) -> anyhow::Result<u64> {
    parse_reply(raw, "the KWin helper refused the input gate")?
        .get("arm")
        .and_then(serde_json::Value::as_u64)
        .filter(|id| *id > 0)
        .ok_or_else(|| anyhow::anyhow!("the KWin helper sent no input gate id"))
}

fn parse_close(raw: &str) -> anyhow::Result<()> {
    let reply: serde_json::Value = serde_json::from_str(raw)?;
    if let Some(error) = reply.get("error").and_then(serde_json::Value::as_str) {
        anyhow::bail!(
            "the KWin helper stays loaded: {error}; run `cua-driver kwin-capture off` again \
             once the action finishes"
        );
    }
    Ok(())
}

fn parse_counts(raw: &str) -> anyhow::Result<GateCounts> {
    let reply = parse_reply(raw, "the KWin input gate did not report")?;
    Ok(serde_json::from_value(reply)?)
}

pub fn parse_snapshot(raw: &str) -> Option<Vec<KwinWindow>> {
    // `raw` is the actual QString payload decoded by zbus, not gdbus's
    // human-readable GVariant rendering. Parsing the display representation is
    // unsafe because GLib may change its quoting/escaping for valid titles.
    let values: Vec<serde_json::Value> = serde_json::from_str(raw).ok()?;

    let mut tokens = HashSet::new();
    let mut active_count = 0usize;
    values
        .into_iter()
        .map(|value| {
            let token = value
                .get("token")
                .and_then(serde_json::Value::as_u64)
                .filter(|token| *token > 0)?;
            if !tokens.insert(token) {
                return None;
            }

            let active = value.get("active")?.as_bool()?;
            if active {
                active_count += 1;
                if active_count > 1 {
                    return None;
                }
            }

            let text = |key: &str| {
                let text = value.get(key).and_then(serde_json::Value::as_str);
                text.unwrap_or_default().to_owned()
            };
            Some(KwinWindow {
                token,
                pid: u32::try_from(value.get("pid")?.as_u64()?).ok()?,
                title: text("title"),
                app_name: text("app_id"),
                x: json_i32(&value, "x")?,
                y: json_i32(&value, "y")?,
                width: json_u32(&value, "w")?,
                height: json_u32(&value, "h")?,
                active,
                minimized: value.get("minimized")?.as_bool()?,
                stacking: usize::try_from(value.get("stacking")?.as_u64()?).ok()?,
            })
        })
        .collect()
}

fn json_i32(value: &serde_json::Value, key: &str) -> Option<i32> {
    let number = value.get(key)?.as_f64()?;
    (number.is_finite() && number >= i32::MIN as f64 && number <= i32::MAX as f64)
        .then(|| number.round() as i32)
}

fn json_u32(value: &serde_json::Value, key: &str) -> Option<u32> {
    let number = value.get(key)?.as_f64()?;
    (number.is_finite() && number >= 0.0 && number <= u32::MAX as f64)
        .then(|| number.round() as u32)
}

/// KWin's own support report, which names its version. No permission needed.
pub(crate) fn support_information() -> Option<String> {
    gdbus_call_to(KWIN_DEST, "/KWin", "org.kde.KWin.supportInformation", &[])
}

fn dbus_call(method: &str, args: &[String]) -> Option<String> {
    gdbus_call_to(
        DBUS_DEST,
        DBUS_PATH,
        &format!("{DBUS_IFACE}.{method}"),
        args,
    )
}

fn gdbus_call_to(
    destination: &str,
    object_path: &str,
    method: &str,
    args: &[String],
) -> Option<String> {
    let mut command = Command::new("gdbus");
    command
        .args(["call", "--session", "--dest", destination])
        .args(["--object-path", object_path, "--method", method])
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    let child = command.spawn().ok()?;
    wait_timeout(child, CALL_TIMEOUT)
}

fn wait_timeout(mut child: std::process::Child, timeout: Duration) -> Option<String> {
    use std::io::Read;

    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        stdout.read_to_end(&mut bytes).ok()?;
        String::from_utf8(bytes).ok()
    });
    let deadline = cua_driver_core::desktop_state::foreground::operation_deadline(timeout);
    let exited =
        cua_driver_core::process::wait_or_kill(&mut child, deadline, Duration::from_millis(10));
    let answer = reader.join().ok().flatten();
    exited.ok()??.success().then_some(answer)?
}

fn is_trusted_kwin(pid: u32, helper_owner: &str) -> bool {
    let Some(owner_raw) = dbus_call("GetNameOwner", &[KWIN_DEST.to_owned()]) else {
        return false;
    };
    parse_quoted_string(&owner_raw).as_deref() == Some(helper_owner) && is_trusted_kwin_process(pid)
}

pub(super) fn is_trusted_kwin_process(pid: u32) -> bool {
    let comm = std::fs::read_to_string(format!("/proc/{pid}/comm")).ok();
    if !matches!(
        comm.as_deref().map(str::trim),
        Some("kwin_wayland" | ".kwin_wayland-w")
    ) {
        return false;
    }

    match crate::proc_fs::running_executable(pid) {
        Some(exe) => exe.is_system_program(&["kwin_wayland", ".kwin_wayland-wrapped"]),
        None => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kwinrc_starts_the_helper_only_with_its_own_key_set_true_under_plugins() {
        assert!(autostart_set(
            "[Plugins]\ncua_kwin_target_helperEnabled=true\n"
        ));
        assert!(autostart_set("[Desktops]\nRows=1\n\n[Plugins]\nblurEnabled=false\ncua_kwin_target_helperEnabled = true\n"));
        assert!(!autostart_set(
            "[Plugins]\ncua_kwin_target_helperEnabled=false\n"
        ));
        assert!(!autostart_set("[Plugins]\nblurEnabled=true\n"));
        // The same key under another group is not KWin's plugin switch.
        assert!(!autostart_set(
            "[Plugins]\n[Other]\ncua_kwin_target_helperEnabled=true\n"
        ));
        assert!(!autostart_set(""));
    }

    #[test]
    fn the_status_line_says_what_is_missing_and_how_to_get_it() {
        assert_eq!(
            describe(true, Some(2), true),
            "kwin helper: loaded (protocol 2), starts with KWin"
        );
        // Loaded by hand: gone after the next login unless turned on.
        assert!(describe(true, Some(2), false).contains("until KWin restarts"));
        assert!(describe(true, Some(1), true).contains("needs protocol 2"));
        let stopped = describe(true, None, true);
        assert!(stopped.contains("installed but not loaded"));
        assert!(stopped.contains("`cua-driver kwin-capture on`"));
        assert!(describe(false, None, false).contains("not installed"));
    }

    #[test]
    fn the_active_window_is_read_from_the_snapshot() {
        let raw = r#"[{"uuid":"aa","active":false},{"uuid":"bb","active":true}]"#;
        assert_eq!(parse_active_uuid(raw).as_deref(), Some("bb"));
        assert_eq!(parse_active_uuid(r#"[{"uuid":"aa","active":false}]"#), None);
        // A protocol 1 helper sends no uuid.
        assert_eq!(parse_active_uuid(r#"[{"token":1,"active":true}]"#), None);
    }

    #[test]
    fn an_arm_reply_is_an_id_or_the_helper_s_refusal() {
        assert_eq!(parse_arm(r#"{"arm":3}"#).unwrap(), 3);
        let refused = parse_arm(r#"{"error":"another input gate is armed"}"#).unwrap_err();
        assert_eq!(
            refused.to_string(),
            "the KWin helper refused the input gate: another input gate is armed"
        );
        assert!(parse_arm(r#"{"arm":0}"#).is_err());
        assert!(parse_arm("{}").is_err());
    }

    #[test]
    fn the_helper_unloads_only_once_no_gate_is_armed() {
        parse_close(r#"{"closed":true}"#).unwrap();
        let refused = parse_close(r#"{"error":"an input gate is armed"}"#).unwrap_err();
        assert!(
            refused
                .to_string()
                .starts_with("the KWin helper stays loaded: an input gate is armed"),
            "{refused}"
        );
    }

    #[test]
    fn focus_reply_reads_active_flag_and_defaults_none_when_omitted() {
        let active =
            parse_focus(r#"{"known":true,"keyboard":true,"pointer":false,"active":true}"#).unwrap();
        assert_eq!(active.active, Some(true));
        assert!(active.into_compositor_focus().holds_keyboard());

        let inactive =
            parse_focus(r#"{"known":true,"keyboard":true,"pointer":false,"active":false}"#)
                .unwrap();
        assert_eq!(inactive.active, Some(false));
        assert!(!inactive.into_compositor_focus().holds_keyboard());

        let missing_active =
            parse_focus(r#"{"known":true,"keyboard":true,"pointer":false}"#).unwrap();
        assert_eq!(missing_active.active, None);
        assert!(missing_active.into_compositor_focus().holds_keyboard());

        let missing_active_unfocused =
            parse_focus(r#"{"known":true,"keyboard":false,"pointer":false}"#).unwrap();
        assert_eq!(missing_active_unfocused.active, None);
        assert!(!missing_active_unfocused
            .into_compositor_focus()
            .holds_keyboard());

        let missing_active_unknown =
            parse_focus(r#"{"known":false,"keyboard":true,"pointer":false}"#).unwrap();
        assert_eq!(missing_active_unknown.active, None);
        assert!(!missing_active_unknown
            .into_compositor_focus()
            .holds_keyboard());
    }

    #[test]
    fn gate_counts_are_read_or_the_missing_gate_is_reported() {
        assert_eq!(
            parse_counts(r#"{"passed":4,"dropped":1}"#).unwrap(),
            GateCounts {
                passed: 4,
                dropped: 1
            }
        );
        let missing = parse_counts(r#"{"error":"this input gate is not armed"}"#).unwrap_err();
        assert_eq!(
            missing.to_string(),
            "the KWin input gate did not report: this input gate is not armed"
        );
    }
}
