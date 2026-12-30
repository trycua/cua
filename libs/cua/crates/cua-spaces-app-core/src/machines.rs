// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The Machines page's list: the machines a shell found (this machine, the
//! account's machines on the relay, hosts added by address) and the
//! account's devices, with each computer listed once.
//!
//! A Mac set up with `cua host setup` is a relay machine ("gamma-4 Mac
//! Studio", its id a machine id) and, once the app signs in there, also an
//! enrolled device ("gamma-4.example.com", `dev_…`). The relay keeps no
//! link between the two, so [`merge`] matches them:
//!
//! 1. the same id;
//! 2. this device and this machine;
//! 3. the hostname the machine's cua-spacesd reported equals the device's
//!    name (devices are named after their hostname);
//! 4. the same name;
//! 5. the device's name is a hostname whose first label is the machine's
//!    first word (`gamma-4.example.com` and `gamma-4 Mac Studio`).
//!
//! Steps 3 to 5 merge only a pair that matches nobody else, on either
//! side, and whose systems agree: two Macs that share a name stay two
//! rows. The merged row keeps the machine's id (what `on="host:<id>"`
//! takes) and its name, and is online when the app reached it or the
//! relay sees it connected. A device that matches no machine is listed on
//! its own, marked `device_only`: it is not a host, so New Space's "Run
//! on" never offers it.
//!
//! [`page_rows`] is the whole Machines page from what a shell has: this
//! machine, the machines its Spaces list shows (a machine sharing its own
//! desktop, `relay:<machine>`, and a machine that provides Spaces), what
//! the relay says of each, and the account's devices, merged. Every UI
//! (the SwiftUI app, the web UI in the Mac app and in Electron) lists
//! these rows.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::host::THIS_MACHINE_ID;
use crate::model::{Space, SpaceOs, SpaceProvider, SpaceStatus};

/// A device whose last session is this recent counts as online.
pub const DEVICE_ONLINE_SECS: u64 = 15 * 60;

/// A machine a shell found.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MachineIn {
    /// Machine id (`this-mac`, a relay machine id, a direct host's name).
    pub id: String,
    /// Display name.
    #[serde(default)]
    pub name: String,
    /// The app reached it just now.
    #[serde(default)]
    pub online: bool,
    /// The relay sees it connected (`None`: the shell does not know).
    #[serde(default)]
    pub presence: Option<bool>,
    /// The hostname its cua-spacesd reported, when the app reached it.
    #[serde(default)]
    pub hostname: Option<String>,
    /// `macos`, `linux`, `windows`, or empty.
    #[serde(default)]
    pub os: String,
    /// The machine this app runs on.
    #[serde(default)]
    pub current: bool,
}

/// One of the account's devices.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceIn {
    /// `dev_…`.
    pub id: String,
    /// Its name (by default its hostname).
    #[serde(default)]
    pub name: String,
    /// `macos`, `windows`, `linux` (any case), or empty.
    #[serde(default)]
    pub platform: String,
    /// Last session (Unix seconds).
    #[serde(default)]
    pub last_seen: Option<u64>,
    /// This device.
    #[serde(default)]
    pub current: bool,
    /// `pending`, `enrolled`, `expired`, `revoked`, or empty.
    #[serde(default)]
    pub state: String,
}

/// What [`merge`] reads.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MachinesInput {
    /// Machines, in the order the page lists them.
    #[serde(default)]
    pub machines: Vec<MachineIn>,
    /// The account's devices.
    #[serde(default)]
    pub devices: Vec<DeviceIn>,
    /// Unix seconds.
    #[serde(default)]
    pub now: u64,
}

/// One row of the Machines page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MachineOut {
    /// The machine's id (a device's id for a device of its own).
    pub id: String,
    /// The machine's name (the device's when the machine has none).
    pub name: String,
    /// Reached just now, connected to the relay, or (a device of its own)
    /// in a session in the last [`DEVICE_ONLINE_SECS`].
    pub online: bool,
    /// The device listed in this row, if any.
    pub device: Option<String>,
    /// A device that is none of the machines: listed, never a "Run on"
    /// choice.
    pub device_only: bool,
    /// The machine this app runs on.
    pub current: bool,
}

/// A hostname or name as compared: trimmed, lowercase, no trailing dot.
fn key(name: &str) -> String {
    name.trim().trim_end_matches('.').to_lowercase()
}

/// A name that is a hostname with a domain (`gamma-4.example.com`): its
/// first label.
fn host_label(name: &str) -> Option<String> {
    let k = key(name);
    if k.contains(char::is_whitespace) || !k.contains('.') {
        return None;
    }
    let first = k.split('.').next()?;
    (!first.is_empty()).then(|| first.to_string())
}

/// The first word of a display name ("gamma-4" of "gamma-4 Mac Studio").
fn first_word(name: &str) -> Option<String> {
    let k = key(name);
    let w = k.split_whitespace().next()?;
    (k.contains(char::is_whitespace) && !w.is_empty()).then(|| w.to_string())
}

/// A device's platform as a machine's `os`.
fn platform_os(platform: &str) -> String {
    match platform.trim().to_lowercase().as_str() {
        "darwin" | "mac" | "macos" => "macos".into(),
        other => other.to_string(),
    }
}

/// Their systems do not rule the pair out.
fn same_system(m: &MachineIn, d: &DeviceIn) -> bool {
    let os = platform_os(&d.platform);
    m.os.is_empty() || os.is_empty() || m.os.eq_ignore_ascii_case(&os)
}

/// Pairs `devices[d]` with `machines[m]` by `rule`, only where the pair is
/// the one match on both sides among the ones still open.
fn pair_unique(
    input: &MachinesInput,
    machine_of: &mut [Option<usize>],
    taken: &mut [bool],
    rule: impl Fn(&MachineIn, &DeviceIn) -> bool,
) {
    let open_machines: Vec<usize> = (0..input.machines.len())
        .filter(|&m| !taken[m] && !input.machines[m].current)
        .collect();
    let open_devices: Vec<usize> = (0..input.devices.len())
        .filter(|&d| machine_of[d].is_none() && !input.devices[d].current)
        .collect();
    let matches = |m: usize, d: usize| {
        let (mi, di) = (&input.machines[m], &input.devices[d]);
        same_system(mi, di) && rule(mi, di)
    };
    let mut pairs = Vec::new();
    for &d in &open_devices {
        let ms: Vec<usize> = open_machines
            .iter()
            .copied()
            .filter(|&m| matches(m, d))
            .collect();
        let [m] = ms[..] else { continue };
        if open_devices.iter().filter(|&&o| matches(m, o)).count() == 1 {
            pairs.push((m, d));
        }
    }
    for (m, d) in pairs {
        machine_of[d] = Some(m);
        taken[m] = true;
    }
}

/// The machines, each with the device that is the same computer, then the
/// devices that are none of them. Revoked devices are left out.
pub fn merge(input: &MachinesInput) -> Vec<MachineOut> {
    let n = input.machines.len();
    let mut machine_of: Vec<Option<usize>> = vec![None; input.devices.len()];
    let mut taken = vec![false; n];
    // 1. The same id.
    for (d, dev) in input.devices.iter().enumerate() {
        if let Some(m) = input.machines.iter().position(|m| m.id == dev.id)
            && !taken[m]
        {
            machine_of[d] = Some(m);
            taken[m] = true;
        }
    }
    // 2. This device is this machine.
    if let Some(m) = input.machines.iter().position(|m| m.current)
        && !taken[m]
        && let Some(d) = input
            .devices
            .iter()
            .enumerate()
            .find(|(d, dev)| dev.current && machine_of[*d].is_none())
            .map(|(d, _)| d)
    {
        machine_of[d] = Some(m);
        taken[m] = true;
    }
    // 3. The hostname it reported is the device's name.
    pair_unique(input, &mut machine_of, &mut taken, |m, d| {
        m.hostname
            .as_deref()
            .is_some_and(|h| !key(h).is_empty() && key(h) == key(&d.name))
    });
    // 4. The same name.
    pair_unique(input, &mut machine_of, &mut taken, |m, d| {
        !key(&m.name).is_empty() && key(&m.name) == key(&d.name)
    });
    // 5. A hostname device and a machine named after its first label.
    pair_unique(input, &mut machine_of, &mut taken, |m, d| {
        host_label(&d.name).is_some_and(|l| {
            first_word(&m.name).as_deref() == Some(l.as_str())
                || m.hostname.as_deref().and_then(host_label).as_deref() == Some(l.as_str())
        })
    });

    let mut out: Vec<MachineOut> = input
        .machines
        .iter()
        .enumerate()
        .map(|(i, m)| {
            let device = input
                .devices
                .iter()
                .zip(&machine_of)
                .find(|(_, of)| **of == Some(i))
                .map(|(d, _)| d);
            MachineOut {
                id: m.id.clone(),
                name: if m.name.trim().is_empty() {
                    device.map_or_else(|| m.id.clone(), |d| d.name.clone())
                } else {
                    m.name.clone()
                },
                online: m.online || m.presence == Some(true),
                device: device.map(|d| d.id.clone()),
                device_only: false,
                current: m.current,
            }
        })
        .collect();
    for (d, of) in input.devices.iter().zip(&machine_of) {
        if of.is_some() || d.current || d.state == "revoked" {
            continue;
        }
        out.push(MachineOut {
            id: d.id.clone(),
            name: if d.name.trim().is_empty() {
                d.id.clone()
            } else {
                d.name.clone()
            },
            online: d
                .last_seen
                .is_some_and(|s| input.now.saturating_sub(s) <= DEVICE_ONLINE_SECS),
            device: Some(d.id.clone()),
            device_only: true,
            current: false,
        });
    }
    out
}

/// The machines New Space can create on (`on="host:<id>"`): every row but
/// this machine and the devices of their own.
pub fn run_on_ids(rows: &[MachineOut]) -> Vec<String> {
    rows.iter()
        .filter(|r| !r.current && !r.device_only)
        .map(|r| r.id.clone())
        .collect()
}

/// What [`page_rows`] reads: what a shell knows of its machines.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MachinesPageInput {
    /// The system this app runs on (names the first row "This Mac").
    #[serde(default = "this_host_os")]
    pub host_os: SpaceOs,
    /// The Spaces list as the shell has it (registry rows as Spaces).
    #[serde(default)]
    pub spaces: Vec<Space>,
    /// The account's devices (none while signed out).
    #[serde(default)]
    pub devices: Vec<DeviceIn>,
    /// The hostname each machine's cua-spacesd reported, by machine id.
    #[serde(default)]
    pub hostnames: std::collections::HashMap<String, String>,
    /// Whether the relay sees each machine connected now, by machine id.
    #[serde(default)]
    pub presence: std::collections::HashMap<String, bool>,
    /// Unix seconds.
    #[serde(default)]
    pub now: u64,
}

fn this_host_os() -> SpaceOs {
    SpaceOs::Macos
}

impl Default for MachinesPageInput {
    fn default() -> Self {
        Self {
            host_os: this_host_os(),
            spaces: vec![],
            devices: vec![],
            hostnames: HashMap::new(),
            presence: HashMap::new(),
            now: 0,
        }
    }
}

/// One row of the Machines page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MachinePageRow {
    /// The machine's id (`this-mac`, a relay machine id), or the device's
    /// id for a device of its own.
    pub id: String,
    /// What the page calls it.
    pub name: String,
    /// Reached, connected to the relay, or (a device of its own) in a
    /// session in the last [`DEVICE_ONLINE_SECS`].
    pub online: bool,
    /// `macos`, `linux`, `windows`, or empty when unknown.
    pub os: String,
    /// `local` (this machine), `relay`, or `direct`.
    pub via: String,
    /// The machine this app runs on.
    pub current: bool,
    /// The device listed in this row, if any.
    pub device: Option<String>,
    /// A device that is none of the machines: listed, never a "Run on"
    /// choice, and it has no Spaces or desktop of its own here.
    pub device_only: bool,
    /// The Spaces list's row that is this machine's own desktop
    /// (`this-mac`, `relay:<machine>`), when there is one: the classic
    /// UI's detail for it.
    pub space_id: Option<String>,
    /// Online, but its owner stopped sharing it.
    pub stopped_sharing: bool,
    /// The device's last session (Unix seconds), when it has a device.
    pub last_seen: Option<u64>,
    /// The row's status word, the same in every UI ([`status_word`]):
    /// "Online", "Not sharing" or "Offline".
    #[serde(default)]
    pub status: String,
    /// The Spaces it runs that the Spaces list shows: this machine's local
    /// Spaces, or the Spaces another machine provides (`host`).
    #[serde(default)]
    pub spaces: u32,
    /// "1 Space", "3 Spaces", "No Spaces" ([`spaces_label`]); empty for a
    /// device of its own, which runs no Spaces.
    #[serde(default)]
    pub spaces_label: String,
}

/// A machine that is reachable from here.
pub const ONLINE: &str = "Online";
/// A machine that is connected to the relay but whose owner stopped
/// sharing it (the relay's own word for it, and New Space's "(not
/// sharing)"): every call to it is refused.
pub const NOT_SHARING: &str = "Not sharing";
/// A machine the app did not reach and the relay does not see connected.
pub const OFFLINE: &str = "Offline";

/// A Machines row's status word. A machine is not a Space: it is never
/// "Suspended" or "Not reachable", only online, online but not sharing,
/// or offline.
pub fn status_word(online: bool, stopped_sharing: bool) -> &'static str {
    match (online, stopped_sharing) {
        (false, _) => OFFLINE,
        (true, true) => NOT_SHARING,
        (true, false) => ONLINE,
    }
}

/// "1 Space", "3 Spaces", "No Spaces". For a machine that shares its own
/// desktop see [`desktop_spaces_label`].
pub fn spaces_label(n: u32) -> String {
    match n {
        0 => "No Spaces".into(),
        1 => "1 Space".into(),
        n => format!("{n} Spaces"),
    }
}

/// The words for a machine that shares its own desktop with no Spaces.
pub const DESKTOP_SHARED: &str = "Desktop shared";

/// "Desktop shared", or "Desktop and 2 Spaces" when the machine also
/// provides Spaces. Every UI shows this label for a machine that shares
/// its own desktop.
pub fn desktop_spaces_label(n: u32) -> String {
    match n {
        0 => DESKTOP_SHARED.into(),
        n => format!("Desktop and {}", spaces_label(n)),
    }
}

/// The Spaces on a machine: this machine's local Spaces, or those another
/// machine provides (the classic UI's `hosted_rows`). A machine's own
/// desktop is not one of them. Direct-host children name the host's own
/// Space id (`space_id`) or its direct host name (`direct_alias` when its row
/// id fell back to `space_id` on collision), while relay children name the
/// relay machine id.
fn spaces_on(
    spaces: &[Space],
    id: &str,
    space_id: Option<&str>,
    direct_alias: Option<&str>,
    current: bool,
    via: &str,
) -> u32 {
    let n = spaces
        .iter()
        .filter(|s| {
            if current {
                s.provider == Some(SpaceProvider::Local) && s.id != THIS_MACHINE_ID
            } else {
                let is_direct = s.provider == Some(SpaceProvider::Direct)
                    || s.host.as_deref().is_some_and(|h| h.starts_with("direct:"));
                if (via == "direct") != is_direct {
                    return false;
                }
                s.host.as_deref() == Some(id)
                    || space_id.is_some_and(|sid| s.host.as_deref() == Some(sid))
                    || direct_alias.is_some_and(|alias| s.host.as_deref() == Some(alias))
            }
        })
        .count();
    u32::try_from(n).unwrap_or(u32::MAX)
}

/// Whether a live machine shares its own desktop: this machine's roster
/// entry is `Local`; another machine's desktop does not say it keeps it to
/// itself.
fn shares_own_desktop(spaces: &[Space], space_id: Option<&str>, current: bool, live: bool) -> bool {
    let Some(entry) = space_id.and_then(|id| spaces.iter().find(|s| s.id == id)) else {
        return false;
    };
    live && if current {
        entry.status == SpaceStatus::Local
    } else {
        crate::spaces::sidebar::shares_desktop(entry) != Some(false)
    }
}

/// A Space's error says its machine refused because its owner stopped
/// sharing it (the web UI's `STOPPED_SHARING_ERROR`).
pub(crate) fn says_stopped_sharing(space: &Space) -> bool {
    space
        .sdk
        .as_ref()
        .and_then(|s| s.error.as_deref())
        .is_some_and(|e| e.to_lowercase().contains("stopped sharing"))
}

/// A Space's error says the relay lists its computer offline (the SDK's
/// connect reason, [`cua_spaces_contract::presence::LISTED_OFFLINE`]).
pub(crate) fn says_listed_offline(space: &Space) -> bool {
    space
        .sdk
        .as_ref()
        .filter(|s| !s.reachable)
        .and_then(|s| s.error.as_deref())
        .is_some_and(cua_spaces_contract::presence::says_listed_offline)
}

/// The machine id (`on="host:<id>"`) of a direct host added by address
/// (`provider: "direct"`, `id: "direct:<addr>"`, no host above it) that
/// advertises `host_spaces`. Ordinary direct Spaces without `host_spaces`
/// return `None`.
pub(crate) fn direct_host_id(space: &Space) -> Option<&str> {
    if space.provider != Some(SpaceProvider::Direct)
        || space.host.as_deref().is_some_and(|h| !h.is_empty())
    {
        return None;
    }
    let rest = space.id.strip_prefix("direct:").filter(|r| !r.is_empty())?;
    if !crate::spaces::has_feature(space, crate::spaces::sidebar::HOST_SPACES_FEATURE) {
        return None;
    }
    let name = space.name.trim();
    Some(if name.is_empty() { rest } else { name })
}

/// Whether `space` is a direct host registered by address that advertises
/// `host_spaces` (with no host above it).
pub fn is_direct_host(space: &Space) -> bool {
    direct_host_id(space).is_some()
}

/// The machine and connection kind (`relay` or `direct`) whose own entry
/// `space` is: a relay machine (`relay:<machine>`, no host above it) or a
/// direct host advertising `host_spaces` (`direct:<addr>`, no host above it).
fn own_desktop(space: &Space) -> Option<(&str, &'static str)> {
    if space.provider == Some(SpaceProvider::Relay) && space.host.is_none() {
        return space
            .id
            .strip_prefix("relay:")
            .filter(|own| !own.is_empty() && !own.contains('/') && !own.starts_with("space-"))
            .map(|own| (own, "relay"));
    }
    direct_host_id(space).map(|own| (own, "direct"))
}

/// A Space's system as a machine's `os`: empty when unknown, so it never
/// keeps a machine and its device apart.
fn os_word(os: SpaceOs) -> String {
    match os {
        SpaceOs::Unknown => String::new(),
        os => os.as_str().into(),
    }
}

/// The Machines page: this machine first, then the machines the Spaces
/// list shows (in its order), then the account's devices that are none
/// of them; each computer once ([`merge`]).
pub fn page_rows(input: &MachinesPageInput) -> Vec<MachinePageRow> {
    struct Extra {
        via: &'static str,
        space_id: Option<String>,
        /// The direct host's preferred `direct_host_id` (or orphan child host key),
        /// kept so a name-keyed direct child still finds its host when `id` fell
        /// back to `space_id` on collision with `this-mac` or a relay machine.
        direct_name: Option<String>,
        stopped_sharing: bool,
        /// Its row's connect failed because the relay lists it offline.
        listed_offline: bool,
    }
    // Reserve this machine and every relay machine id upfront so a direct host
    // named "this-mac" or sharing a relay machine's id always gets a unique id
    // regardless of roster order.
    let mut reserved_ids: HashSet<&str> = HashSet::from([THIS_MACHINE_ID]);
    let mut direct_space_ids: HashSet<&str> = HashSet::new();
    for space in &input.spaces {
        match own_desktop(space) {
            Some((own, "relay")) => {
                reserved_ids.insert(own);
            }
            Some((_, "direct")) => {
                direct_space_ids.insert(space.id.as_str());
            }
            Some(_) => {}
            None => {
                if space.provider != Some(SpaceProvider::Direct)
                    && let Some(host) = space
                        .host
                        .as_deref()
                        .filter(|h| !h.is_empty() && !h.starts_with("direct:"))
                {
                    reserved_ids.insert(host);
                }
            }
        }
    }
    let mut machines = vec![MachineIn {
        id: THIS_MACHINE_ID.into(),
        name: input.host_os.this_machine().into(),
        online: true,
        os: os_word(input.host_os),
        current: true,
        ..Default::default()
    }];
    let mut extra = vec![Extra {
        via: "local",
        space_id: input
            .spaces
            .iter()
            .find(|s| s.id == THIS_MACHINE_ID)
            .map(|s| s.id.clone()),
        direct_name: None,
        stopped_sharing: false,
        listed_offline: false,
    }];
    let pick_direct_id = |preferred: &str,
                          fallback: &str,
                          own_space_id: Option<&str>,
                          existing: Option<usize>,
                          machines: &[MachineIn]|
     -> String {
        let taken = |cand: &str| {
            reserved_ids.contains(cand)
                || (direct_space_ids.contains(cand) && own_space_id != Some(cand))
                || machines
                    .iter()
                    .enumerate()
                    .any(|(j, m)| Some(j) != existing && m.id == cand)
        };
        let mut id = if taken(preferred) {
            fallback.to_string()
        } else {
            preferred.to_string()
        };
        let mut n = 2usize;
        while taken(&id) {
            id = format!("{fallback}#{n}");
            n += 1;
        }
        id
    };
    for space in &input.spaces {
        if let Some((own, via)) = own_desktop(space) {
            // A machine that refused because its owner stopped sharing it
            // is connected (that is how it refused), not offline.
            let stopped = says_stopped_sharing(space);
            let online =
                matches!(space.status, SpaceStatus::Running | SpaceStatus::Local) || stopped;
            let existing = if via == "direct" {
                // Never match `this-mac` or a relay row by name, and never merge
                // two distinct direct hosts that happen to share a display name.
                machines
                    .iter()
                    .zip(&extra)
                    .position(|(_, ex)| ex.space_id.as_deref() == Some(space.id.as_str()))
                    .or_else(|| {
                        machines.iter().zip(&extra).position(|(m, ex)| {
                            ex.via == "direct"
                                && ex.space_id.is_none()
                                && (m.id == space.id
                                    || m.id == own
                                    || ex.direct_name.as_deref() == Some(space.id.as_str())
                                    || ex.direct_name.as_deref() == Some(own))
                        })
                    })
            } else {
                machines.iter().zip(&extra).position(|(m, ex)| {
                    (m.id == own && (ex.via == "relay" || m.current))
                        || ex.space_id.as_deref() == Some(space.id.as_str())
                })
            };
            let id = if via == "direct" {
                pick_direct_id(own, &space.id, Some(&space.id), existing, &machines)
            } else {
                own.into()
            };
            let name = if via == "direct" {
                let trimmed = space.name.trim();
                if trimmed.is_empty() {
                    own.into()
                } else {
                    trimmed.into()
                }
            } else {
                space.name.clone()
            };
            let row = MachineIn {
                id,
                name,
                online,
                os: os_word(space.os),
                ..Default::default()
            };
            let e = Extra {
                via,
                space_id: Some(space.id.clone()),
                direct_name: (via == "direct").then(|| own.to_string()),
                stopped_sharing: stopped,
                listed_offline: via == "relay" && says_listed_offline(space),
            };
            match existing {
                Some(i) if !machines[i].current => {
                    machines[i] = row;
                    extra[i] = e;
                }
                Some(_) => {}
                None => {
                    machines.push(row);
                    extra.push(e);
                }
            }
            continue;
        }
        let Some(host) = space.host.as_deref().filter(|h| !h.is_empty()) else {
            continue;
        };
        let via = if space.provider == Some(SpaceProvider::Direct) || host.starts_with("direct:") {
            "direct"
        } else {
            "relay"
        };
        if machines.iter().zip(&extra).any(|(m, e)| {
            (m.id == host && (e.via == via || (via == "relay" && m.current)))
                || (e.via == via && e.space_id.as_deref() == Some(host))
                || (via == "direct" && e.via == "direct" && e.direct_name.as_deref() == Some(host))
        }) {
            continue;
        }
        let id = if via == "direct" {
            let fallback = if host.starts_with("direct:") {
                host.to_string()
            } else {
                format!("direct:{host}")
            };
            let own_space_id = host.starts_with("direct:").then_some(host);
            pick_direct_id(host, &fallback, own_space_id, None, &machines)
        } else {
            host.into()
        };
        machines.push(MachineIn {
            id,
            name: space.host_name.clone().unwrap_or_else(|| host.into()),
            online: true,
            ..Default::default()
        });
        extra.push(Extra {
            via,
            space_id: None,
            direct_name: (via == "direct").then(|| host.to_string()),
            stopped_sharing: false,
            listed_offline: false,
        });
    }
    for (m, e) in machines.iter_mut().zip(&extra) {
        if let Some(h) = input.hostnames.get(&m.id).filter(|h| !h.is_empty()) {
            m.hostname = Some(h.clone());
        }
        if !m.current && e.via == "relay" {
            // The Spaces list read the relay just now; the shell's presence
            // can be older (another, slower read). When the list's connect
            // found the computer offline, that is its presence.
            m.presence = if e.listed_offline {
                Some(false)
            } else {
                input.presence.get(&m.id).copied()
            };
        }
    }
    let merged = merge(&MachinesInput {
        machines: machines.clone(),
        devices: input.devices.clone(),
        now: input.now,
    });
    // `merge` emits every input machine in its exact order before any
    // `device_only` rows, so indexing tracks each machine's `Extra` 1:1
    // without relying on a first-matching `id` scan.
    let mut machine_idx = 0usize;
    merged
        .into_iter()
        .map(|r| {
            let device = r
                .device
                .as_deref()
                .and_then(|d| input.devices.iter().find(|x| x.id == d));
            let last_seen = device.and_then(|d| d.last_seen);
            if r.device_only {
                return MachinePageRow {
                    os: device.map(|d| platform_os(&d.platform)).unwrap_or_default(),
                    via: "relay".into(),
                    space_id: None,
                    stopped_sharing: false,
                    last_seen,
                    status: status_word(r.online, false).into(),
                    spaces: 0,
                    spaces_label: String::new(),
                    id: r.id,
                    name: r.name,
                    online: r.online,
                    current: false,
                    device: r.device,
                    device_only: true,
                };
            }
            let i = machine_idx;
            machine_idx += 1;
            debug_assert_eq!(machines[i].id, r.id);
            let m = &machines[i];
            let os = if m.os.is_empty() {
                device.map(|d| platform_os(&d.platform)).unwrap_or_default()
            } else {
                m.os.clone()
            };
            let stopped_sharing = extra[i].stopped_sharing && r.online;
            let direct_alias = extra[i].direct_name.as_deref().filter(|&alias| {
                extra[i].via == "direct"
                    && alias != r.id
                    && !machines
                        .iter()
                        .zip(&extra)
                        .any(|(other, ex)| ex.via == "direct" && other.id == alias)
                    && extra
                        .iter()
                        .filter(|ex| ex.via == "direct" && ex.direct_name.as_deref() == Some(alias))
                        .count()
                        == 1
            });
            let spaces = spaces_on(
                &input.spaces,
                &r.id,
                extra[i].space_id.as_deref(),
                direct_alias,
                r.current,
                extra[i].via,
            );
            let desktop = shares_own_desktop(
                &input.spaces,
                extra[i].space_id.as_deref(),
                r.current,
                r.online && !stopped_sharing,
            );
            MachinePageRow {
                os,
                via: extra[i].via.into(),
                space_id: extra[i].space_id.clone(),
                stopped_sharing,
                last_seen,
                status: status_word(r.online, stopped_sharing).into(),
                spaces,
                spaces_label: if desktop {
                    desktop_spaces_label(spaces)
                } else {
                    spaces_label(spaces)
                },
                id: r.id,
                name: r.name,
                online: r.online,
                current: r.current,
                device: r.device,
                device_only: false,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_800_000_000;

    fn this_mac() -> MachineIn {
        MachineIn {
            id: "this-mac".into(),
            name: "This Mac".into(),
            online: true,
            os: "macos".into(),
            current: true,
            ..Default::default()
        }
    }

    fn relay(id: &str, name: &str, online: bool) -> MachineIn {
        MachineIn {
            id: id.into(),
            name: name.into(),
            online,
            os: "macos".into(),
            ..Default::default()
        }
    }

    fn device(id: &str, name: &str) -> DeviceIn {
        DeviceIn {
            id: id.into(),
            name: name.into(),
            platform: "macos".into(),
            last_seen: Some(NOW - 3_600),
            state: "enrolled".into(),
            ..Default::default()
        }
    }

    fn input(machines: Vec<MachineIn>, devices: Vec<DeviceIn>) -> MachinesInput {
        MachinesInput {
            machines,
            devices,
            now: NOW,
        }
    }

    fn names(rows: &[MachineOut]) -> Vec<&str> {
        rows.iter().map(|r| r.name.as_str()).collect()
    }

    #[test]
    fn a_relay_machine_and_its_device_are_one_row_named_as_the_machine() {
        // gamma-4 as a relay machine and as an enrolled device.
        let mut current = device("dev_juno", "juno-2.example.com");
        current.current = true;
        let rows = merge(&input(
            vec![
                this_mac(),
                relay(
                    "96fedb7e1be65c3d31fa18587febde2c",
                    "gamma-4 Mac Studio",
                    false,
                ),
            ],
            vec![
                device("dev_2278814aabab5c117d348c6b", "gamma-4.example.com"),
                current,
            ],
        ));
        assert_eq!(names(&rows), ["This Mac", "gamma-4 Mac Studio"]);
        assert_eq!(rows[1].id, "96fedb7e1be65c3d31fa18587febde2c");
        assert_eq!(
            rows[1].device.as_deref(),
            Some("dev_2278814aabab5c117d348c6b")
        );
        assert_eq!(rows[0].device.as_deref(), Some("dev_juno"));
        assert!(!rows[1].device_only);
    }

    #[test]
    fn the_reported_hostname_matches_whatever_the_machine_is_called() {
        let mut m = relay("m1", "Studio", true);
        m.hostname = Some("Build-Box.example.com.".into());
        let rows = merge(&input(
            vec![m],
            vec![device("dev_b", "build-box.example.com")],
        ));
        assert_eq!(names(&rows), ["Studio"]);
        assert_eq!(rows[0].device.as_deref(), Some("dev_b"));
    }

    #[test]
    fn the_same_id_or_the_same_name_merges() {
        let rows = merge(&input(
            vec![relay("dev_a", "Alpha", true), relay("m2", "Beta Mac", true)],
            vec![device("dev_a", "alpha.local"), device("dev_b", "beta mac")],
        ));
        assert_eq!(names(&rows), ["Alpha", "Beta Mac"]);
        assert_eq!(rows[1].device.as_deref(), Some("dev_b"));
    }

    #[test]
    fn two_macs_that_share_a_name_are_not_merged() {
        // Two relay machines named "studio …" and one "studio.lan" device:
        // which one it is cannot be told.
        let rows = merge(&input(
            vec![
                relay("m1", "studio Mac Studio", true),
                relay("m2", "studio Mac mini", true),
            ],
            vec![device("dev_s", "studio.lan")],
        ));
        assert_eq!(
            names(&rows),
            ["studio Mac Studio", "studio Mac mini", "studio.lan"]
        );
        assert!(rows[2].device_only);
        // Nor two devices for one machine.
        let rows = merge(&input(
            vec![relay("m1", "Studio", true)],
            vec![device("dev_1", "Studio"), device("dev_2", "studio")],
        ));
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].device, None);
    }

    #[test]
    fn different_systems_are_not_merged() {
        let mut linux = relay("m1", "box Linux", true);
        linux.os = "linux".into();
        let rows = merge(&input(
            vec![linux],
            vec![device("dev_b", "box.example.com")],
        ));
        assert_eq!(rows.len(), 2);
        assert!(rows[1].device_only);
    }

    #[test]
    fn a_plain_word_device_is_not_a_hostname() {
        let rows = merge(&input(
            vec![relay("m1", "gamma-4 Mac Studio", true)],
            vec![device("dev_g", "gamma-4")],
        ));
        assert_eq!(rows.len(), 2);
    }

    #[test]
    fn online_is_reached_or_connected_to_the_relay() {
        let mut seen = relay("m1", "gamma-4 Mac Studio", false);
        seen.presence = Some(true);
        let mut gone = relay("m2", "Other", false);
        gone.presence = Some(false);
        let rows = merge(&input(
            vec![seen, gone, relay("m3", "Reached", true)],
            vec![device("dev_g", "gamma-4.example.com")],
        ));
        assert_eq!(
            rows.iter().map(|r| r.online).collect::<Vec<_>>(),
            [true, false, true]
        );
    }

    #[test]
    fn a_device_alone_is_online_after_a_recent_session_and_never_a_run_on_choice() {
        let mut recent = device("dev_r", "Laptop");
        recent.last_seen = Some(NOW - 60);
        let mut revoked = device("dev_x", "Lost phone");
        revoked.state = "revoked".into();
        let rows = merge(&input(
            vec![this_mac(), relay("m1", "Studio", false)],
            vec![recent, device("dev_o", "Old"), revoked],
        ));
        assert_eq!(names(&rows), ["This Mac", "Studio", "Laptop", "Old"]);
        assert!(rows[2].online && !rows[3].online);
        assert!(rows[2].device_only && rows[3].device_only);
        assert_eq!(run_on_ids(&rows), ["m1"]);
    }

    fn space(v: serde_json::Value) -> Space {
        let mut base = serde_json::json!({
            "name": "", "os": "linux", "status": "running", "detail": "",
            "lastUsedAt": 0, "scene": "linux-terminal"
        });
        for (k, val) in v.as_object().unwrap() {
            base[k] = val.clone();
        }
        serde_json::from_value(base).unwrap()
    }

    #[test]
    fn the_page_lists_this_machine_its_machines_and_devices_of_their_own() {
        let mut current = device("dev_me", "juno-2.example.com");
        current.current = true;
        let rows = page_rows(&MachinesPageInput {
            spaces: vec![
                space(
                    serde_json::json!({"id": "this-mac", "name": "This Mac", "os": "macos", "status": "local"}),
                ),
                space(
                    serde_json::json!({"id": "local:fbd1", "name": "fbd1", "status": "suspended", "provider": "local"}),
                ),
                // A machine sharing its desktop; its system unknown.
                space(serde_json::json!({
                    "id": "relay:b695", "name": "studio.local", "os": "unknown",
                    "status": "suspended", "provider": "relay",
                    "sdk": {"features": [], "spacesdVersion": "", "reachable": false,
                            "error": "unauthenticated: studio.local stopped sharing: ask its owner"}
                })),
                // A Space a machine provides, with no row of its own.
                space(serde_json::json!({
                    "id": "relay:m-mini/space-1", "name": "dev box", "status": "running",
                    "provider": "relay", "host": "m-mini", "hostName": "Spare mini"
                })),
            ],
            devices: vec![
                current,
                device("dev_s", "studio.local"),
                device("dev_lap", "Laptop"),
            ],
            presence: [("m-mini".to_string(), false)].into(),
            now: NOW,
            ..Default::default()
        });
        let lines: Vec<String> = rows
            .iter()
            .map(|r| {
                format!(
                    "{} {} {} {} {:?} {:?} {}",
                    r.name, r.via, r.os, r.online, r.device, r.space_id, r.device_only
                )
            })
            .collect();
        assert_eq!(
            lines,
            [
                "This Mac local macos true Some(\"dev_me\") Some(\"this-mac\") false",
                // Unknown system, same name: one computer; online, since it
                // refused because its owner stopped sharing.
                "studio.local relay macos true Some(\"dev_s\") Some(\"relay:b695\") false",
                "Spare mini relay  true None None false",
                "Laptop relay macos false Some(\"dev_lap\") None true",
            ]
        );
        assert!(rows[1].stopped_sharing);
        assert_eq!(rows[3].last_seen, Some(NOW - 3_600));
        assert_eq!(run_on_ids(&merge_rows(&rows)), ["b695", "m-mini"]);
        // One status word and Spaces count per row, for every UI.
        let words: Vec<(&str, &str)> = rows
            .iter()
            .map(|r| (r.status.as_str(), r.spaces_label.as_str()))
            .collect();
        assert_eq!(
            words,
            [
                ("Online", "Desktop and 1 Space"),
                ("Not sharing", "No Spaces"),
                ("Online", "1 Space"),
                ("Offline", ""),
            ]
        );
    }

    /// CUA-1617: your other Mac stopped sharing; the relay lists its
    /// desktop as unreachable (a Space would read "Suspended") and it
    /// provides no Spaces. Every UI says "Not sharing" and "No Spaces",
    /// never a Space's "Suspended" or "Not reachable".
    #[test]
    fn a_machine_that_stopped_sharing_reads_not_sharing_with_no_spaces() {
        let rows = page_rows(&MachinesPageInput {
            spaces: vec![space(serde_json::json!({
                "id": "relay:b695", "name": "Dillons-MacBook-Pro-2.local", "os": "macos",
                "status": "suspended", "provider": "relay",
                "sdk": {"features": [], "spacesdVersion": "", "reachable": false,
                        "error": "unauthenticated: Dillons-MacBook-Pro-2.local stopped sharing: ask its owner to Resume sharing (or run `cua host start` there)"}
            }))],
            presence: [("b695".to_string(), false)].into(),
            now: NOW,
            ..Default::default()
        });
        let r = &rows[1];
        assert_eq!(
            (
                r.online,
                r.status.as_str(),
                r.spaces,
                r.spaces_label.as_str()
            ),
            (true, NOT_SHARING, 0, "No Spaces")
        );
        // Unreachable without a refusal: offline, not "Suspended".
        let rows = page_rows(&MachinesPageInput {
            spaces: vec![space(serde_json::json!({
                "id": "relay:b695", "name": "studio", "os": "macos",
                "status": "suspended", "provider": "relay"
            }))],
            ..Default::default()
        });
        assert_eq!(rows[1].status, OFFLINE);
        assert_eq!(spaces_label(3), "3 Spaces");
    }

    /// CUA-3981: your other computer's app quit. The Spaces list read the
    /// relay just now and its connect says the relay lists it offline, but
    /// the shell's presence (an older read of the relay) still says online.
    /// Home, Computers and Run something's "Where" all read Offline, and it
    /// is no run-on choice for a live picker. A computer whose connect only
    /// timed out while the relay sees it stays online, as before.
    #[test]
    fn a_computer_the_list_found_offline_is_offline_whatever_an_older_presence_says() {
        let relay_row = |error: &str| {
            space(serde_json::json!({
                "id": "relay:mini01", "name": "mac-mini-01", "os": "macos",
                "status": "suspended", "provider": "relay",
                "sdk": {"features": [], "spacesdVersion": "", "reachable": false, "error": error}
            }))
        };
        let offline = format!(
            "relay:mini01: {} and did not answer (relay: HTTP 502)",
            cua_spaces_contract::presence::LISTED_OFFLINE
        );
        let stale_presence: HashMap<String, bool> = [("mini01".to_string(), true)].into();
        let rows = page_rows(&MachinesPageInput {
            spaces: vec![relay_row(&offline)],
            presence: stale_presence.clone(),
            now: NOW,
            ..Default::default()
        });
        assert_eq!(
            (rows[1].id.as_str(), rows[1].online, rows[1].status.as_str()),
            ("mini01", false, OFFLINE)
        );
        // Only a probe that timed out: the relay's word stands.
        let rows = page_rows(&MachinesPageInput {
            spaces: vec![relay_row("timed out")],
            presence: stale_presence,
            now: NOW,
            ..Default::default()
        });
        assert_eq!((rows[1].online, rows[1].status.as_str()), (true, ONLINE));
    }

    fn label_of(spaces: Vec<serde_json::Value>, id: &str) -> (u32, String) {
        let rows = page_rows(&MachinesPageInput {
            spaces: spaces.into_iter().map(space).collect(),
            now: NOW,
            ..Default::default()
        });
        let r = rows.iter().find(|r| r.id == id).unwrap();
        (r.spaces, r.spaces_label.clone())
    }

    fn desktop(id: &str, features: &[&str]) -> serde_json::Value {
        serde_json::json!({
            "id": format!("relay:{id}"), "name": id, "os": "macos",
            "status": "running", "provider": "relay",
            "sdk": {"features": features, "spacesdVersion": "", "reachable": true}
        })
    }

    fn hosted(id: &str, n: u32, status: &str) -> serde_json::Value {
        serde_json::json!({
            "id": format!("relay:{id}/space-{n}"), "name": format!("s{n}"),
            "status": status, "provider": "relay", "host": id
        })
    }

    fn this_mac_space(status: &str) -> serde_json::Value {
        serde_json::json!({"id": "this-mac", "name": "This Mac", "os": "macos", "status": status})
    }

    fn local_space(n: u32, status: &str) -> serde_json::Value {
        serde_json::json!({"id": format!("local:s{n}"), "name": format!("s{n}"), "status": status, "provider": "local"})
    }

    #[test]
    fn a_machine_sharing_only_its_desktop_reads_desktop_shared() {
        assert_eq!(
            label_of(vec![desktop("m-mini", &["desktop_stream"])], "m-mini"),
            (0, "Desktop shared".into())
        );
        assert_eq!(
            label_of(vec![this_mac_space("local")], "this-mac"),
            (0, "Desktop shared".into())
        );
    }

    #[test]
    fn a_machine_sharing_its_desktop_and_spaces_reads_desktop_and_the_count() {
        assert_eq!(
            label_of(
                vec![
                    desktop("m-mini", &["desktop_stream"]),
                    hosted("m-mini", 1, "running")
                ],
                "m-mini"
            ),
            (1, "Desktop and 1 Space".into())
        );
        assert_eq!(
            label_of(
                vec![
                    this_mac_space("local"),
                    local_space(1, "running"),
                    local_space(2, "suspended")
                ],
                "this-mac"
            ),
            (2, "Desktop and 2 Spaces".into())
        );
    }

    #[test]
    fn a_machine_providing_only_spaces_reads_the_count() {
        assert_eq!(
            label_of(
                vec![hosted("m-box", 1, "running"), hosted("m-box", 2, "running")],
                "m-box"
            ),
            (2, "2 Spaces".into())
        );
        assert_eq!(
            label_of(
                vec![
                    desktop("m-x", &["host_spaces"]),
                    hosted("m-x", 1, "running")
                ],
                "m-x"
            ),
            (1, "1 Space".into())
        );
        assert_eq!(
            label_of(
                vec![this_mac_space("suspended"), local_space(1, "running")],
                "this-mac"
            ),
            (1, "1 Space".into())
        );
    }

    #[test]
    fn the_desktop_words_never_replace_offline_stopped_or_device_rows() {
        // Offline desktop.
        let mut off = desktop("m-off", &["desktop_stream"]);
        off["status"] = "suspended".into();
        let rows = page_rows(&MachinesPageInput {
            spaces: vec![space(off)],
            now: NOW,
            ..Default::default()
        });
        assert_eq!(
            (rows[1].status.as_str(), rows[1].spaces_label.as_str()),
            (OFFLINE, "No Spaces")
        );
        // Stopped sharing.
        let rows = page_rows(&MachinesPageInput {
            spaces: vec![space(serde_json::json!({
                "id": "relay:b695", "name": "b", "os": "macos",
                "status": "suspended", "provider": "relay",
                "sdk": {"features": ["desktop_stream"], "spacesdVersion": "", "reachable": false,
                        "error": "b stopped sharing: ask its owner"}
            }))],
            now: NOW,
            ..Default::default()
        });
        assert_eq!(
            (rows[1].status.as_str(), rows[1].spaces_label.as_str()),
            (NOT_SHARING, "No Spaces")
        );
        // A device of its own.
        let rows = page_rows(&MachinesPageInput {
            devices: vec![device("dev_x", "Phone")],
            now: NOW,
            ..Default::default()
        });
        assert_eq!(rows[1].spaces_label, "");
        // An older daemon reporting no features counts as sharing.
        assert_eq!(
            label_of(vec![desktop("m-old", &[])], "m-old"),
            (0, "Desktop shared".into())
        );
    }

    fn merge_rows(rows: &[MachinePageRow]) -> Vec<MachineOut> {
        rows.iter()
            .map(|r| MachineOut {
                id: r.id.clone(),
                name: r.name.clone(),
                online: r.online,
                device: r.device.clone(),
                device_only: r.device_only,
                current: r.current,
            })
            .collect()
    }

    /// Every "Run on" choice the page makes from the merged rows is a
    /// machine `on="host:<id>"` resolves (a relay machine's id), never a
    /// device's.
    #[test]
    fn every_offered_placement_is_a_machine() {
        use crate::model::Location;
        use crate::wizard::{self, SpaceHost, WizardEnv};
        let rows = merge(&input(
            vec![
                this_mac(),
                relay(
                    "96fedb7e1be65c3d31fa18587febde2c",
                    "gamma-4 Mac Studio",
                    true,
                ),
            ],
            vec![
                device("dev_2278814aabab5c117d348c6b", "gamma-4.example.com"),
                device("dev_lap", "Laptop"),
            ],
        ));
        let machines: Vec<&str> = ["96fedb7e1be65c3d31fa18587febde2c"].into();
        let env = WizardEnv {
            hosts: rows
                .iter()
                .filter(|r| run_on_ids(&rows).contains(&r.id))
                .map(|r| SpaceHost {
                    id: r.id.clone(),
                    name: r.name.clone(),
                    via: "relay".into(),
                    online: r.online,
                    os: "macos".into(),
                    limits: vec![],
                    load: None,
                })
                .collect(),
            default_location: Location::Local,
            local_available: true,
            local_reason: None,
            local_backends: Some(vec!["docker".into()]),
            local_details: None,
            max_cpus: 8,
            host_arch: Some("arm64".into()),
            lume_source: None,
            linux_source: None,
            storage: None,
            clouds: vec![],
            experiments: crate::experiments::Experiments::default(),
            gpus: None,
            name_seed: None,
        };
        let state = wizard::initial(&env);
        let offered: Vec<String> = wizard::placement_options(&state, &env)
            .into_iter()
            .filter_map(|o| o.id.strip_prefix("host:").map(str::to_string))
            .collect();
        assert_eq!(offered, machines);
    }

    #[test]
    fn a_direct_host_with_host_spaces_is_a_computer_and_ordinary_direct_spaces_stay_spaces() {
        use crate::checklist::{ChecklistAction, ChecklistSeen, observe_from};
        use crate::machines_view::{self, MachinesViewInput};
        use crate::spaces::{self, sidebar};

        let host_only = space(serde_json::json!({
            "id": "direct:10.0.0.5:3211",
            "name": "example-linux-host",
            "os": "linux",
            "status": "running",
            "provider": "direct",
            "sdk": {"features": ["host_spaces"], "spacesdVersion": "0.17.2", "reachable": true}
        }));
        let plain_direct = space(serde_json::json!({
            "id": "direct:10.0.0.6:3211",
            "name": "plain-box",
            "os": "linux",
            "status": "running",
            "provider": "direct",
            "sdk": {"features": ["desktop_stream"], "spacesdVersion": "0.17.2", "reachable": true}
        }));
        let empty_direct = space(serde_json::json!({
            "id": "direct:10.0.0.7:3211",
            "name": "bare-box",
            "os": "windows",
            "status": "running",
            "provider": "direct",
            "sdk": {"features": [], "spacesdVersion": "", "reachable": true}
        }));
        assert!(is_direct_host(&host_only));
        assert!(!is_direct_host(&plain_direct));
        assert!(!is_direct_host(&empty_direct));
        assert!(spaces::is_machine_desktop(&host_only));
        assert!(spaces::is_remote_desktop(&host_only));
        assert!(!spaces::is_machine_desktop(&plain_direct));
        assert!(sidebar::is_your_machine(&host_only));
        assert!(!sidebar::is_your_machine(&plain_direct));
        assert_eq!(sidebar::shares_desktop(&host_only), Some(false));

        let rows = page_rows(&MachinesPageInput {
            spaces: vec![
                host_only.clone(),
                plain_direct.clone(),
                empty_direct.clone(),
            ],
            presence: [("example-linux-host".to_string(), false)].into(),
            now: NOW,
            ..Default::default()
        });
        assert_eq!(rows.len(), 2);
        let h = &rows[1];
        assert_eq!(h.id, "example-linux-host");
        assert_eq!(h.name, "example-linux-host");
        assert_eq!(h.via, "direct");
        assert_eq!(h.os, "linux");
        assert!(h.online);
        assert_eq!(h.status, ONLINE);
        assert_eq!(h.space_id.as_deref(), Some("direct:10.0.0.5:3211"));
        assert_eq!(h.spaces, 0);
        assert_eq!(h.spaces_label, "No Spaces");

        // Spaces-only direct host is not counted as an openable Space; plain direct Spaces are.
        let openable: Vec<String> = spaces::openable_spaces(&[
            host_only.clone(),
            plain_direct.clone(),
            empty_direct.clone(),
        ])
        .into_iter()
        .map(|s| s.id)
        .collect();
        assert_eq!(openable, ["direct:10.0.0.6:3211", "direct:10.0.0.7:3211"]);
        assert_eq!(spaces::on_count(std::slice::from_ref(&host_only)), 0);
        assert_eq!(
            observe_from(&ChecklistSeen {
                machines: rows.clone(),
                spaces: vec![host_only.clone()],
                ..Default::default()
            }),
            ChecklistAction::Observe {
                other_machine: true,
                has_space: false,
                agent_ran: false,
            }
        );

        // Detail action targets `host:<name>`, not `host:direct:<addr>`.
        let detail = sidebar::detail_for(&host_only, None, None, None);
        assert_eq!(
            detail.new_space.as_ref().map(|n| n.on.as_str()),
            Some("host:example-linux-host")
        );

        // Machines view marks it Ready for Spaces, Direct, enabled for New Space, no relay remove.
        let view = machines_view::view(&MachinesViewInput {
            page: MachinesPageInput {
                spaces: vec![host_only],
                now: NOW,
                ..Default::default()
            },
            ..Default::default()
        });
        let vm = view
            .machines
            .iter()
            .find(|m| m.id == "example-linux-host")
            .unwrap();
        assert_eq!(vm.line, "Ready for Spaces");
        assert!(vm.online);
        assert!(vm.desktop.is_none());
        assert!(vm.new_space.enabled);
        assert_eq!(vm.new_space.on, "host:example-linux-host");
        assert!(vm.remove.is_none());
        assert!(
            vm.details
                .iter()
                .any(|f| f.label == "Connection" && f.value == "Direct")
        );
        assert!(vm.toggles.iter().any(|t| t.id == "spaces" && t.on));
        assert!(vm.toggles.iter().any(|t| t.id == "desktop" && !t.on));
    }

    #[test]
    fn direct_host_children_desktop_sharing_and_offline_status_are_handled_cleanly() {
        use crate::machines_view::{self, MachinesViewInput};
        use crate::spaces::{self, sidebar};

        let host_with_desktop = space(serde_json::json!({
            "id": "direct:10.0.0.5:3211",
            "name": "lab-box",
            "os": "linux",
            "status": "running",
            "provider": "direct",
            "sdk": {"features": ["desktop_stream", "host_spaces"], "spacesdVersion": "0.17.2", "reachable": true}
        }));
        let child = space(serde_json::json!({
            "id": "direct:10.0.0.5:41000",
            "name": "dev-space",
            "os": "linux",
            "status": "running",
            "provider": "direct",
            "host": "direct:10.0.0.5:3211",
            "hostName": "lab-box",
            "sdk": {"features": ["desktop_stream", "host_spaces"], "spacesdVersion": "0.17.2", "reachable": true}
        }));
        // A hosted child with `host` set is a Space, never a computer.
        assert!(!is_direct_host(&child));
        assert!(!spaces::is_machine_desktop(&child));

        // Either roster order yields one computer row with 1 hosted Space.
        for list in [
            vec![host_with_desktop.clone(), child.clone()],
            vec![child.clone(), host_with_desktop.clone()],
        ] {
            let rows = page_rows(&MachinesPageInput {
                spaces: list.clone(),
                now: NOW,
                ..Default::default()
            });
            assert_eq!(rows.len(), 2);
            let h = &rows[1];
            assert_eq!(h.id, "lab-box");
            assert_eq!(h.via, "direct");
            assert_eq!(h.spaces, 1);
            assert_eq!(h.spaces_label, "Desktop and 1 Space");

            let view = machines_view::view(&MachinesViewInput {
                page: MachinesPageInput {
                    spaces: list,
                    now: NOW,
                    ..Default::default()
                },
                ..Default::default()
            });
            let vm = view.machines.iter().find(|m| m.id == "lab-box").unwrap();
            assert_eq!(vm.spaces.len(), 1);
            assert_eq!(vm.spaces[0].id, "direct:10.0.0.5:41000");
            assert_eq!(vm.line, "Desktop and 1 Space");
            assert!(vm.desktop.is_some());
        }
        assert_eq!(
            sidebar::hosted_rows(
                &[host_with_desktop.clone(), child],
                "direct:10.0.0.5:3211",
                ""
            )
            .len(),
            1
        );
        // A direct host sharing its desktop stays openable.
        assert_eq!(
            spaces::openable_count(std::slice::from_ref(&host_with_desktop)),
            1
        );

        // An offline direct host remains a computer and ignores stale relay presence.
        let offline = space(serde_json::json!({
            "id": "direct:10.0.0.5:3211",
            "name": "lab-box",
            "os": "linux",
            "status": "suspended",
            "provider": "direct",
            "sdk": {"features": ["host_spaces"], "spacesdVersion": "0.17.2", "reachable": false}
        }));
        let rows = page_rows(&MachinesPageInput {
            spaces: vec![offline.clone()],
            presence: [("lab-box".to_string(), true)].into(),
            now: NOW,
            ..Default::default()
        });
        assert_eq!(rows.len(), 2);
        assert!(!rows[1].online);
        assert_eq!(rows[1].status, OFFLINE);
        assert_eq!(spaces::openable_count(&[offline]), 0);

        // An offline child without the host's own row still reports via direct.
        let orphan_child = space(serde_json::json!({
            "id": "direct:10.0.0.9:41001",
            "name": "dev-2",
            "os": "linux",
            "status": "running",
            "provider": "direct",
            "host": "direct:10.0.0.9:3211",
            "hostName": "remote-box"
        }));
        let rows = page_rows(&MachinesPageInput {
            spaces: vec![orphan_child],
            now: NOW,
            ..Default::default()
        });
        assert_eq!(rows[1].via, "direct");
        assert_eq!(rows[1].name, "remote-box");
    }

    #[test]
    fn direct_host_named_this_mac_or_colliding_with_relay_keeps_unique_id_and_via() {
        use crate::machines_view::{self, MachinesViewInput, MachinesViewRelay};
        use std::collections::HashSet;

        let this_mac_entry = space(this_mac_space("local"));
        let direct_this_mac = space(serde_json::json!({
            "id": "direct:10.0.0.8:3211",
            "name": "this-mac",
            "os": "linux",
            "status": "running",
            "provider": "direct",
            "sdk": {"features": ["host_spaces"], "spacesdVersion": "0.17.2", "reachable": true}
        }));
        let relay_m1 = space(serde_json::json!({
            "id": "relay:m1",
            "name": "Relay m1",
            "os": "macos",
            "status": "running",
            "provider": "relay",
            "sdk": {"features": ["desktop_stream", "host_spaces"], "spacesdVersion": "0.17.2", "reachable": true}
        }));
        let direct_m1 = space(serde_json::json!({
            "id": "direct:10.0.0.5:3211",
            "name": "m1",
            "os": "linux",
            "status": "suspended",
            "provider": "direct",
            "sdk": {"features": ["host_spaces"], "spacesdVersion": "0.17.2", "reachable": false}
        }));
        let relay_child = space(serde_json::json!({
            "id": "relay:m1/space-1",
            "name": "relay-kid",
            "status": "running",
            "provider": "relay",
            "host": "m1"
        }));
        let direct_child = space(serde_json::json!({
            "id": "pending:d1",
            "name": "direct-kid",
            "status": "provisioning",
            "provider": "direct",
            "host": "m1"
        }));
        let blank_direct = space(serde_json::json!({
            "id": "direct:10.0.0.9:3211",
            "name": "   ",
            "os": "linux",
            "status": "running",
            "provider": "direct",
            "sdk": {"features": ["host_spaces"], "spacesdVersion": "0.17.2", "reachable": true}
        }));

        // Both roster orders produce unique row IDs and never drop or overwrite either host.
        for list in [
            vec![
                this_mac_entry.clone(),
                relay_m1.clone(),
                direct_m1.clone(),
                direct_this_mac.clone(),
                relay_child.clone(),
                direct_child.clone(),
                blank_direct.clone(),
            ],
            vec![
                direct_child.clone(),
                direct_m1.clone(),
                direct_this_mac.clone(),
                relay_m1.clone(),
                relay_child.clone(),
                this_mac_entry.clone(),
                blank_direct.clone(),
            ],
        ] {
            let rows = page_rows(&MachinesPageInput {
                spaces: list.clone(),
                presence: [("m1".to_string(), true)].into(),
                now: NOW,
                ..Default::default()
            });
            let ids: HashSet<&str> = rows.iter().map(|r| r.id.as_str()).collect();
            assert_eq!(ids.len(), rows.len(), "duplicate row ids: {rows:?}");

            let local = rows.iter().find(|r| r.current).unwrap();
            assert_eq!(local.id, THIS_MACHINE_ID);
            assert_eq!(local.via, "local");

            let d_this = rows
                .iter()
                .find(|r| r.space_id.as_deref() == Some("direct:10.0.0.8:3211"))
                .expect("direct host named this-mac must not be dropped");
            assert_eq!(d_this.id, "direct:10.0.0.8:3211");
            assert_eq!(d_this.via, "direct");
            assert!(!d_this.current);
            assert_eq!(d_this.name, "this-mac");

            let r_m1 = rows.iter().find(|r| r.id == "m1").unwrap();
            assert_eq!(r_m1.via, "relay");
            assert_eq!(r_m1.space_id.as_deref(), Some("relay:m1"));
            assert_eq!(r_m1.spaces, 1);

            let d_m1 = rows
                .iter()
                .find(|r| r.space_id.as_deref() == Some("direct:10.0.0.5:3211"))
                .unwrap();
            assert_eq!(d_m1.id, "direct:10.0.0.5:3211");
            assert_eq!(d_m1.via, "direct");
            assert_eq!(d_m1.name, "m1");
            assert!(
                !d_m1.online,
                "relay presence must not flip direct host online"
            );
            assert_eq!(d_m1.spaces, 1);

            let blank = rows
                .iter()
                .find(|r| r.space_id.as_deref() == Some("direct:10.0.0.9:3211"))
                .unwrap();
            assert_eq!(blank.id, "10.0.0.9:3211");
            assert_eq!(blank.name, "10.0.0.9:3211");

            // Even with a colliding relay record in `input.relay`, the direct host never
            // inherits relay role, owner_email, provides_spaces, or rename actions.
            let view = machines_view::view(&MachinesViewInput {
                page: MachinesPageInput {
                    spaces: list,
                    now: NOW,
                    ..Default::default()
                },
                relay: vec![MachinesViewRelay {
                    id: "direct:10.0.0.5:3211".into(),
                    role: "owner".into(),
                    team: None,
                    owner_email: Some("owner@example.com".into()),
                    provides_spaces: Some(false),
                }],
                ..Default::default()
            });
            let d_vm = view
                .machines
                .iter()
                .find(|m| m.id == "direct:10.0.0.5:3211")
                .unwrap();
            assert!(d_vm.rename.is_none());
            assert!(d_vm.shared_by.is_none());
            assert!(d_vm.remove.is_none());
            assert!(d_vm.toggles.iter().any(|t| t.id == "spaces" && t.on));
        }

        // Direct row supplied explicitly via `input.rows` with the same `id` as a shared
        // relay machine is also isolated from relay metadata.
        let direct_row = MachinePageRow {
            id: "m1".into(),
            name: "m1".into(),
            online: true,
            os: "linux".into(),
            via: "direct".into(),
            current: false,
            device: None,
            device_only: false,
            space_id: Some("direct:10.0.0.5:3211".into()),
            stopped_sharing: false,
            last_seen: None,
            status: ONLINE.into(),
            spaces: 0,
            spaces_label: "No Spaces".into(),
        };
        let view = machines_view::view(&MachinesViewInput {
            page: MachinesPageInput {
                spaces: vec![direct_m1],
                now: NOW,
                ..Default::default()
            },
            rows: Some(vec![direct_row]),
            relay: vec![MachinesViewRelay {
                id: "m1".into(),
                role: "shared".into(),
                team: None,
                owner_email: Some("teammate@example.com".into()),
                provides_spaces: Some(false),
            }],
            ..Default::default()
        });
        let vm = view.machines.iter().find(|m| m.id == "m1").unwrap();
        assert!(vm.shared_by.is_none());
        assert!(vm.rename.is_none());
        assert!(vm.remove.is_none());
        assert!(vm.toggles.iter().any(|t| t.id == "spaces" && t.on));
    }
}
