// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The Machines page as every UI draws it: the list in groups ("Your
//! machines" (a signed-in machine that shares nothing is a row there, in the
//! state "Signed in, not sharing"), a collapsed "Offline for 30+ days", "Team
//! machines"), one
//! muted line per row, and each machine's page (its name and rename, the
//! "Let other computers control this desktop" switch, the Spaces on it as
//! links, New Space here, Details, and Remove from account).
//!
//! The page is about the hardware. Opening, starting, stopping, teleporting
//! to or dropping files on a Space belong to the Space, so a machine's
//! Space rows only lead to the Space's own page.
//!
//! [`view`] reads the rows [`crate::machines::page_rows`] lists, what the
//! relay says of each machine, This machine's host state and a few facts
//! the shell knows about the computer it runs on. The SwiftUI app, the web
//! UI in the Mac app and in Electron all draw this one view.

use serde::{Deserialize, Serialize};

use crate::host::{
    DESKTOP_HELP, DESKTOP_SWITCH, HostActionId, HostConfirm, HostState, SPACES_HELP, SPACES_SWITCH,
};
use crate::machines::{self, MachinePageRow, MachinesPageInput};
pub use crate::machines_health::{
    ISSUES_TITLE, MachinesViewCheck, MachinesViewHealth, MachinesViewIssue, MachinesViewIssueAction,
};
use crate::model::{Space, SpaceOs, SpaceProvider, SpaceStatus};

/// A machine offline for this long goes under "Offline for 30+ days".
pub const OLD_AFTER_SECS: u64 = 30 * 24 * 60 * 60;

/// What the relay says of one of the account's machines (the SDK's
/// `RelayMachine`, the fields the page reads).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MachinesViewRelay {
    /// Machine id.
    pub id: String,
    /// `owner`, or `shared` for a machine someone shares with you.
    #[serde(default)]
    pub role: String,
    /// The team you reach it through, for a team machine.
    #[serde(default)]
    pub team: Option<String>,
    /// Its owner's email, when the relay says.
    #[serde(default)]
    pub owner_email: Option<String>,
    /// It lets your other machines create Spaces (`None`: it did not say).
    #[serde(default)]
    pub provides_spaces: Option<bool>,
}

/// What the shell knows about the computer it runs on.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MachinesViewAbout {
    /// Its name ("Ada's MacBook Pro").
    #[serde(default)]
    pub computer_name: String,
    /// The app's version ("0.9.1").
    #[serde(default)]
    pub app_version: String,
    /// Its system and version ("macOS 26.5.2").
    #[serde(default)]
    pub os_version: String,
}

/// What [`view`] reads.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MachinesViewInput {
    /// What the rows are listed from ([`machines::page_rows`]).
    #[serde(default)]
    pub page: MachinesPageInput,
    /// The account's relay machines (none while signed out).
    #[serde(default)]
    pub relay: Vec<MachinesViewRelay>,
    /// This machine's host state (`None` while it loads).
    #[serde(default)]
    pub host: Option<HostState>,
    /// This computer.
    #[serde(default)]
    pub about: MachinesViewAbout,
    /// The rows when the shell already listed them (an older host's rows,
    /// merged by the web UI); `None`: [`machines::page_rows`] of `page`.
    #[serde(default)]
    pub rows: Option<Vec<MachinePageRow>>,
    /// What each machine's daemon reported of its health, by row id, for
    /// the machines whose `health_target` the shell checked
    /// ([`crate::machines_health`]).
    #[serde(default)]
    pub health: Vec<MachinesViewHealth>,
    /// The Cua Spaces update this app found (its version); empty when this
    /// app is the newest release.
    #[serde(default)]
    pub app_update: String,
    /// That update is downloaded and ready to restart into.
    #[serde(default)]
    pub app_update_ready: bool,
    /// The user's clouds (`cloud_status`, [`crate::cloud_page::input_from_status`]);
    /// `None`: not read (no Clouds group).
    #[serde(default)]
    pub clouds: Option<crate::cloud_page::CloudsInput>,
}

/// One of the two switches on a machine's page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MachinesViewToggle {
    /// `spaces` or `desktop`.
    pub id: String,
    /// "Let other computers create Spaces here", "Let other computers control
    /// this desktop".
    pub label: String,
    /// One line under it.
    pub help: String,
    /// On now.
    pub on: bool,
    /// Changed here (This machine); another machine's are read-only.
    pub editable: bool,
    /// Can be flipped now.
    pub enabled: bool,
    /// What flipping it runs, in order (the host's actions).
    #[serde(default)]
    pub actions: Vec<HostActionId>,
    /// Before This machine is set up: flipping it opens the setup form
    /// with this profile (`desktop` or `spare`).
    #[serde(default)]
    pub setup: Option<String>,
}

/// A Space on a machine: a link to the Space's own page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MachinesViewSpace {
    /// The Space's id (its page).
    pub id: String,
    /// Its name.
    pub name: String,
    /// Its system ("Ubuntu 24.04.5 LTS", "macOS").
    pub os: String,
    /// Its status word ("Running", "Stopped").
    pub status: String,
    /// Running (the green dot).
    pub running: bool,
}

/// A machine's own desktop, listed first under "Spaces on this computer"
/// when it shares it, as any Space row (its name, system, status), with a
/// quiet "Desktop" label. It is not one of the Spaces counted (the sidebar
/// and the machine's line leave it out).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MachinesViewDesktop {
    /// The Space's id (its page).
    pub id: String,
    /// Its name, as the Spaces list names it.
    pub name: String,
    /// Its system ("Ubuntu 24.04.5 LTS", "macOS").
    pub os: String,
    /// Its status word ("Running", "Stopped").
    pub status: String,
    /// Running (the green dot).
    pub running: bool,
    /// "Desktop".
    pub label: String,
}

/// New Space here: the wizard with this machine chosen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MachinesViewNewSpace {
    /// "New Space here".
    pub label: String,
    /// The wizard's placement (`local`, `host:<id>`).
    pub on: String,
    /// Can be pressed now.
    pub enabled: bool,
    /// Why not, when it cannot.
    #[serde(default)]
    pub help: Option<String>,
}

/// Rename: what the new name is saved on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MachinesViewRename {
    /// `host` (This machine's host setup), `machine` (another machine of
    /// yours on the relay) or `device` (one of your devices).
    pub target: String,
    /// The id it is saved under (the relay machine's or the device's).
    pub id: String,
    /// The dialog's title.
    pub title: String,
    /// Its confirming button.
    pub confirm_label: String,
}

/// Remove from account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MachinesViewRemove {
    /// "Remove from account".
    pub label: String,
    /// Can be pressed now.
    pub enabled: bool,
    /// Why not, when it cannot.
    #[serde(default)]
    pub help: Option<String>,
    /// This machine: its host setup is removed (the host's `remove`).
    pub host: bool,
    /// Another machine: it leaves the relay directory (`relay:<id>`).
    #[serde(default)]
    pub machine: Option<String>,
    /// The device on it, revoked too.
    #[serde(default)]
    pub device: Option<String>,
    /// Asked first.
    pub confirm: HostConfirm,
}

/// A label and its value under Details.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MachinesViewFact {
    /// "OS", "App", "Connection", "Service".
    pub label: String,
    /// Its value.
    pub value: String,
}

/// One machine: its list row and its page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MachinesViewMachine {
    /// The row's id ([`MachinePageRow::id`]).
    pub id: String,
    /// Its name.
    pub name: String,
    /// "This Mac" on the machine this app runs on.
    #[serde(default)]
    pub badge: Option<String>,
    /// The row's one muted line ("2 Spaces running", "Ready for Spaces",
    /// "Offline").
    pub line: String,
    /// Usable now (the green dot): online and sharing.
    pub online: bool,
    /// The dot's tint for its issues: `warn`, `fail`, or empty.
    #[serde(default)]
    pub health: String,
    /// What the shell passes to `Spaces.machine_health` to check it: empty
    /// for This Mac, its id for another of your machines; `None` when it
    /// can't be checked from here (offline, not yours).
    #[serde(default)]
    pub health_target: Option<String>,
    /// `macos`, `linux`, `windows`, or empty.
    pub os: String,
    /// The machine this app runs on.
    pub current: bool,
    /// Someone shares it with you (a team machine).
    pub team: bool,
    /// The page's status line ("Online", "Offline"; "Online, 1 thing to
    /// fix" when it has issues, so the words agree with the dot).
    pub status: String,
    /// After the status: who shares it ("Shared by your team").
    #[serde(default)]
    pub shared_by: Option<String>,
    /// Rename, when it can be renamed from here.
    #[serde(default)]
    pub rename: Option<MachinesViewRename>,
    /// "Issues".
    #[serde(default)]
    pub issues_title: String,
    /// What is wrong, one sentence each with its fix; empty when healthy
    /// (the section is hidden then) or offline.
    #[serde(default)]
    pub issues: Vec<MachinesViewIssue>,
    /// One line over the switches (offline, signed out).
    #[serde(default)]
    pub notice: Option<String>,
    /// The notice's button (Sign In).
    #[serde(default)]
    pub notice_action: Option<crate::host::HostAction>,
    /// Create Spaces here, then control this desktop (This Mac: the
    /// desktop switch only).
    pub toggles: Vec<MachinesViewToggle>,
    /// Under read-only switches: where they change.
    #[serde(default)]
    pub toggles_note: Option<String>,
    /// "Spaces on this computer".
    pub spaces_title: String,
    /// The Spaces on it.
    pub spaces: Vec<MachinesViewSpace>,
    /// Its own desktop, when it shares it (shown above `spaces`).
    #[serde(default)]
    pub desktop: Option<MachinesViewDesktop>,
    /// When it has none.
    #[serde(default)]
    pub spaces_empty: Option<String>,
    /// New Space here.
    pub new_space: MachinesViewNewSpace,
    /// "Details" (collapsed).
    pub details_title: String,
    /// OS, App, Connection, Service.
    pub details: Vec<MachinesViewFact>,
    /// Remove from account (none for a team machine).
    #[serde(default)]
    pub remove: Option<MachinesViewRemove>,
}

/// "Remove old computers": every machine of the group that can go.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MachinesViewRemoveAll {
    /// "Remove old computers".
    pub label: String,
    /// Asked first.
    pub confirm: HostConfirm,
    /// What each removal does.
    pub removes: Vec<MachinesViewRemove>,
}

/// A group of the list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MachinesViewGroup {
    /// `yours`, `old` or `team`.
    pub id: String,
    /// "Your computers", "Offline for 30+ days (2)", "Team computers".
    pub title: String,
    /// Collapsed until opened (the old machines).
    pub collapsed: bool,
    /// Its machines' ids, in order.
    pub ids: Vec<String>,
    /// Remove old machines.
    #[serde(default)]
    pub remove_all: Option<MachinesViewRemoveAll>,
}

/// The Machines page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MachinesView {
    /// "3 computers, 2 online".
    pub summary: String,
    /// The list's groups (only those with machines).
    pub groups: Vec<MachinesViewGroup>,
    /// Every machine, in list order.
    pub machines: Vec<MachinesViewMachine>,
    /// The Clouds group and each cloud's page.
    #[serde(default)]
    pub clouds: crate::cloud_page::CloudsView,
    /// The list's sections, top to bottom: `clouds` (always first, so it
    /// stays in view above a long machine list), then each of `groups` by id.
    #[serde(default)]
    pub order: Vec<String>,
}

/// The quiet label on a machine's own desktop among its Spaces.
pub const DESKTOP_LABEL: &str = "Desktop";
/// "Your computers".
pub const YOURS_TITLE: &str = "Your computers";
/// The state of a row that is only a signed-in machine: it can't run Spaces
/// and nothing is shared from it.
pub const DEVICE_LINE: &str = "Signed in, not sharing";
/// "Team computers".
pub const TEAM_TITLE: &str = "Team computers";
/// The button that removes a machine.
pub const REMOVE_LABEL: &str = "Remove from account";
/// The button that revokes a signed-in machine that shares nothing.
pub const REVOKE_LABEL: &str = "Revoke";
/// The button that opens New Space with the machine chosen.
pub const NEW_SPACE_LABEL: &str = "New Space here";
/// Under another machine's switches.
pub const OFFLINE_NOTICE: &str = "This computer is offline. Open Cua Spaces on it to use it.";

/// "just now", "5 minutes ago", "1 day ago", "9 days ago".
pub fn ago(then_secs: u64, now_secs: u64) -> String {
    let s = now_secs.saturating_sub(then_secs);
    let (n, unit) = match s {
        0..=59 => return "just now".into(),
        60..=3599 => (s / 60, "minute"),
        3600..=86_399 => (s / 3600, "hour"),
        _ => (s / 86_400, "day"),
    };
    format!("{n} {unit}{} ago", if n == 1 { "" } else { "s" })
}

/// "1 Space", "3 Spaces".
fn spaces_n(n: usize) -> String {
    format!("{n} Space{}", if n == 1 { "" } else { "s" })
}

/// "that Mac", "that PC", "that computer".
pub(crate) fn that_machine(os: &str) -> &'static str {
    match os {
        "macos" => "that Mac",
        "windows" => "that PC",
        _ => "that computer",
    }
}

/// The Spaces on a machine: this machine's local Spaces, or the ones
/// another machine provides. Never a machine's own desktop.
fn spaces_on<'a>(spaces: &'a [Space], row: &MachinePageRow) -> Vec<&'a Space> {
    if row.device_only {
        return vec![];
    }
    spaces
        .iter()
        .filter(|s| {
            if row.current {
                s.provider == Some(SpaceProvider::Local) && s.id != crate::host::THIS_MACHINE_ID
            } else if row.via == "direct" {
                // A host added by address has no machine id in `host`: the
                // Spaces it provides name its own record.
                row.space_id
                    .as_deref()
                    .is_some_and(|id| s.host.as_deref() == Some(id))
            } else {
                s.host.as_deref() == Some(row.id.as_str())
            }
        })
        .collect()
}

fn running(s: &Space) -> bool {
    matches!(s.status, SpaceStatus::Running)
}

fn space_os(s: &Space) -> String {
    s.os_pretty_name
        .clone()
        .filter(|n| !n.trim().is_empty())
        .unwrap_or_else(|| match s.os {
            SpaceOs::Unknown => String::new(),
            os => os.label().into(),
        })
}

fn os_label(os: &str) -> String {
    SpaceOs::parse(os).map_or_else(String::new, |o| o.label().to_string())
}

/// When an offline machine was last seen ("9 days ago"), for its Details;
/// the row and status line say only "Offline".
fn last_seen_text(last_seen: Option<u64>, now: u64) -> Option<String> {
    last_seen.filter(|t| *t > 0).map(|t| ago(t, now))
}

/// This Mac's status word while the service that shares it is down.
pub const SERVICE_STOPPED: &str = "Service stopped";

/// Whether the service that should be sharing This Mac is down: it is set
/// up, something is on to share and sharing was not stopped, but the
/// service does not run (the same test the issue uses).
pub fn service_down(s: &HostState) -> bool {
    s.configured
        && !s.paused_signed_out
        && s.sharing
        && (s.share_desktop || s.provide_spaces)
        && s.service_installed
        && !s.service_running
}

/// What a machine's switches show and do.
struct Switches {
    provide: bool,
    share: bool,
}

/// This machine's switch on its page: "Let other computers control this
/// desktop", off until the person turns it on. ("Let other computers create
/// Spaces here" is a Settings row on this Mac.) Both switches off is fine:
/// the machine just is not shared, with no error.
fn host_toggles(s: Option<&HostState>) -> Vec<MachinesViewToggle> {
    let help = DESKTOP_HELP;
    let Some(s) = s.filter(|s| s.configured) else {
        // Before setup: the switch opens the setup form with the screen on.
        return vec![MachinesViewToggle {
            id: "desktop".into(),
            label: DESKTOP_SWITCH.into(),
            help: help.into(),
            on: false,
            editable: true,
            enabled: s.is_some(),
            actions: vec![],
            setup: Some("desktop".into()),
        }];
    };
    // Stopped sharing reads as the switch off.
    let live = s.sharing || s.paused_signed_out;
    let on = s.share_desktop && live;
    let actions = if on {
        vec![HostActionId::HideDesktop]
    } else {
        let mut a = vec![];
        if !s.share_desktop {
            a.push(HostActionId::ShareDesktop);
        }
        if !live {
            a.push(HostActionId::ResumeSharing);
        }
        a
    };
    vec![MachinesViewToggle {
        id: "desktop".into(),
        label: DESKTOP_SWITCH.into(),
        help: help.into(),
        on,
        editable: true,
        enabled: !s.paused_signed_out,
        actions,
        setup: None,
    }]
}

/// Another machine's switches: read-only, showing what it does.
fn remote_toggles(sw: &Switches, team: bool) -> Vec<MachinesViewToggle> {
    let t = |id: &str, label: &str, help: &str, on: bool| MachinesViewToggle {
        id: id.into(),
        label: label.into(),
        help: help.into(),
        on,
        editable: false,
        enabled: false,
        actions: vec![],
        setup: None,
    };
    let mut out = vec![t("spaces", SPACES_SWITCH, SPACES_HELP, sw.provide)];
    if !team {
        out.push(t("desktop", DESKTOP_SWITCH, DESKTOP_HELP, sw.share));
    }
    out
}

/// The confirmation before a machine leaves the account.
fn remove_confirm(name: &str, current: bool, device_only: bool) -> HostConfirm {
    let message = if current {
        "Everyone connected is disconnected, the host service is uninstalled and \
         this computer leaves your computers. Turning a switch on again sets it up again."
            .to_string()
    } else if device_only {
        format!(
            "{name} will no longer see or reach your computers. Signing in on it again adds it back."
        )
    } else {
        format!(
            "{name} leaves your computers, and its Spaces are no longer listed here. \
             Setting it up again on it adds it back."
        )
    };
    HostConfirm {
        title: if device_only {
            format!("Revoke \u{201c}{name}\u{201d}?")
        } else {
            format!("Remove \u{201c}{name}\u{201d} from your account?")
        },
        message,
        confirm_label: if device_only { "Revoke" } else { "Remove" }.into(),
        cancel_label: "Cancel".into(),
    }
}

/// The Machines page.
pub fn view(input: &MachinesViewInput) -> MachinesView {
    let rows = input
        .rows
        .clone()
        .unwrap_or_else(|| machines::page_rows(&input.page));
    let now = input.page.now;
    let spaces = &input.page.spaces;
    let host = input.host.as_ref();
    let mut list = Vec::with_capacity(rows.len());
    let mut yours = vec![];
    let mut old = vec![];
    let mut team_ids = vec![];
    let mut old_removes = vec![];
    let local_version = rows
        .iter()
        .find(|r| r.current)
        .and_then(|r| input.health.iter().find(|h| h.id == r.id))
        .map(|h| h.cua_version.as_str())
        .filter(|v| !v.is_empty());
    for row in &rows {
        let relay = input.relay.iter().find(|r| r.id == row.id);
        let team = !row.current && relay.is_some_and(|r| !r.role.is_empty() && r.role != "owner");
        let on = spaces_on(spaces, row);
        // One status for This Mac, drawn the same in the header, the list
        // and the issues: its host says whether it shares at all and
        // whether the service that shares it runs.
        let svc_down = row.current && host.is_some_and(service_down);
        let stopped = row.stopped_sharing
            || (row.current
                && host.is_some_and(|s| s.configured && !s.paused_signed_out && !s.sharing));
        let n_running = on.iter().filter(|s| running(s)).count();
        let own_space = row
            .space_id
            .as_deref()
            .and_then(|id| spaces.iter().find(|s| s.id == id));
        let sw = if row.current {
            // As its switches show them: stopped sharing is both off.
            let live = |s: &HostState| s.configured && (s.sharing || s.paused_signed_out);
            Switches {
                provide: host.is_some_and(|s| live(s) && s.provide_spaces),
                share: host.is_some_and(|s| live(s) && s.share_desktop),
            }
        } else {
            // A host added by address says what it offers with its spacesd
            // features; a relay machine is read as before (an older daemon
            // reporting no features counts as sharing).
            let direct = row.via == "direct";
            let says = |f: &str| own_space.is_some_and(|s| crate::spaces::has_feature(s, f));
            Switches {
                provide: !row.device_only
                    && (direct && says(crate::spaces::sidebar::HOST_SPACES_FEATURE)
                        || relay
                            .and_then(|r| r.provides_spaces)
                            .unwrap_or(!on.is_empty())),
                share: if direct {
                    says(crate::spaces::feature::DESKTOP_STREAM)
                } else {
                    own_space
                        .is_some_and(|s| crate::spaces::sidebar::shares_desktop(s) != Some(false))
                },
            }
        };
        let live = row.online && !stopped && !svc_down;
        let desktop = own_space
            .filter(|_| live && sw.share)
            .map(|s| MachinesViewDesktop {
                id: s.id.clone(),
                name: s.name.clone(),
                os: space_os(s),
                status: crate::spaces::sidebar::status_text(s),
                running: running(s),
                label: DESKTOP_LABEL.into(),
            });
        let has_desktop = desktop.is_some();
        let name = if row.current {
            host.and_then(|s| s.name.clone())
                .filter(|n| s_nonempty(n))
                .or_else(|| Some(input.about.computer_name.clone()).filter(|n| s_nonempty(n)))
                .unwrap_or_else(|| row.name.clone())
        } else {
            row.name.clone()
        };

        // The row's one line.
        // One short label: no "a · b" chains (the switches show the rest),
        // except a shared desktop's "Desktop and N Spaces".
        let line = if row.device_only {
            DEVICE_LINE.into()
        } else if !row.online {
            machines::OFFLINE.into()
        } else if svc_down {
            SERVICE_STOPPED.into()
        } else if stopped {
            machines::NOT_SHARING.into()
        } else if has_desktop {
            machines::desktop_spaces_label(u32::try_from(on.len()).unwrap_or(u32::MAX))
        } else {
            let mut parts = vec![];
            if n_running > 0 {
                parts.push(format!("{} running", spaces_n(n_running)));
            } else if !on.is_empty() {
                parts.push(spaces_n(on.len()));
            }
            if parts.is_empty() && sw.provide {
                parts.push("Ready for Spaces".into());
            }
            if parts.is_empty() {
                parts.push(machines::spaces_label(0));
            }
            parts.remove(0)
        };

        let status = if row.device_only {
            DEVICE_LINE.into()
        } else if !row.online {
            machines::OFFLINE.into()
        } else if svc_down {
            SERVICE_STOPPED.into()
        } else if stopped {
            machines::NOT_SHARING.into()
        } else {
            machines::ONLINE.into()
        };
        let shared_by = team.then(|| {
            let r = relay.expect("a team computer has a relay row");
            if r.team.as_deref().is_some_and(s_nonempty) {
                "Shared by your team".to_string()
            } else {
                match r.owner_email.as_deref().filter(|e| s_nonempty(e)) {
                    Some(e) => format!("Shared by {e}"),
                    None => "Shared with you".into(),
                }
            }
        });

        let rename = if row.current {
            host.filter(|s| {
                s.configured && s.mode.as_deref() != Some("direct") && !s.paused_signed_out
            })
            .map(|_| ("host", row.id.clone()))
        } else if row.device_only {
            row.device.clone().map(|d| ("device", d))
        } else if relay.is_some_and(|r| r.role == "owner") {
            Some(("machine", row.id.clone()))
        } else {
            None
        }
        .map(|(target, id)| MachinesViewRename {
            target: target.into(),
            id,
            title: "Rename Computer".into(),
            confirm_label: "Rename".into(),
        });

        let (notice, notice_action) = if row.current {
            let p = crate::host::panel(host);
            (p.notice, p.notice_action)
        } else if row.device_only {
            // Nothing is shared from it: its state says so; there is no notice to add.
            (None, None)
        } else if !row.online {
            (Some(OFFLINE_NOTICE.into()), None)
        } else if stopped {
            (
                Some(format!(
                    "Sharing is off on {}. Turn it on there to use it.",
                    that_machine(&row.os)
                )),
                None,
            )
        } else {
            (None, None)
        };

        // A signed-in machine that shares nothing has no Spaces switches.
        let toggles = if row.current {
            host_toggles(host)
        } else if row.device_only {
            vec![]
        } else {
            remote_toggles(&sw, team)
        };
        let toggles_note = if row.current || row.device_only {
            None
        } else if team {
            Some(format!(
                "Its owner changes this on {}.",
                that_machine(&row.os)
            ))
        } else if live {
            Some(format!("Change this on {}.", that_machine(&row.os)))
        } else {
            None
        };

        let new_space = MachinesViewNewSpace {
            label: if row.device_only {
                String::new()
            } else {
                NEW_SPACE_LABEL.into()
            },
            on: if row.current {
                "local".into()
            } else {
                format!("host:{}", row.id)
            },
            enabled: row.current || (!row.device_only && live && sw.provide),
            help: if row.current {
                None
            } else if row.device_only {
                Some("It is signed in, but it does not share this computer.".into())
            } else if !row.online {
                Some("It\u{2019}s offline.".into())
            } else if stopped {
                Some("It isn\u{2019}t sharing.".into())
            } else if !sw.provide {
                Some(format!(
                    "It doesn\u{2019}t let other computers create Spaces. Turn on \u{201c}{}\u{201d} in Settings on {}.",
                    SPACES_SWITCH,
                    that_machine(&row.os)
                ))
            } else {
                None
            },
        };

        let mut details = vec![];
        let mut fact = |label: &str, value: String| {
            if !value.trim().is_empty() {
                details.push(MachinesViewFact {
                    label: label.into(),
                    value,
                });
            }
        };
        if !row.online
            && let Some(seen) = last_seen_text(row.last_seen, now)
        {
            fact("Last seen", seen);
        }
        if row.current {
            fact(
                "OS",
                if s_nonempty(&input.about.os_version) {
                    input.about.os_version.clone()
                } else {
                    os_label(&row.os)
                },
            );
            fact("App", input.about.app_version.clone());
            match host {
                Some(s) if s.configured => {
                    fact(
                        "Connection",
                        if s.mode.as_deref() == Some("direct") {
                            "Direct".into()
                        } else {
                            "via Cua relay".into()
                        },
                    );
                    fact(
                        "Service",
                        if s.service_running {
                            "Running"
                        } else if s.service_installed {
                            "Stopped"
                        } else {
                            "Not installed"
                        }
                        .into(),
                    );
                }
                Some(_) => fact("Connection", "Not shared".into()),
                None => {}
            }
        } else {
            fact(
                "OS",
                own_space
                    .and_then(|s| s.os_pretty_name.clone())
                    .filter(|n| s_nonempty(n))
                    .unwrap_or_else(|| os_label(&row.os)),
            );
            if !row.device_only {
                fact(
                    "Connection",
                    if row.via == "direct" {
                        "Direct".into()
                    } else {
                        "via Cua relay".into()
                    },
                );
                fact(
                    "Service",
                    if !row.online {
                        "Not reachable"
                    } else if stopped {
                        machines::NOT_SHARING
                    } else {
                        "Running"
                    }
                    .into(),
                );
            }
        }

        let remove = if team {
            None
        } else if row.current {
            host.filter(|s| s.configured).map(|_| MachinesViewRemove {
                label: REMOVE_LABEL.into(),
                enabled: true,
                help: None,
                host: true,
                machine: None,
                device: None,
                confirm: remove_confirm(&name, true, false),
            })
        } else if row.device_only {
            Some(MachinesViewRemove {
                label: REVOKE_LABEL.into(),
                enabled: true,
                help: None,
                host: false,
                machine: None,
                device: row.device.clone(),
                confirm: remove_confirm(&name, false, true),
            })
        } else if row.via == "direct" {
            // A host added by address is forgotten where it was added (the
            // Spaces list): the relay has no machine of that id to remove.
            None
        } else {
            // The relay takes a machine off only while it is not
            // connected: one that is online would register again.
            Some(MachinesViewRemove {
                label: REMOVE_LABEL.into(),
                enabled: !row.online,
                help: row.online.then(|| {
                    format!(
                        "It\u{2019}s online. Remove it on {}, or here once it\u{2019}s offline.",
                        that_machine(&row.os)
                    )
                }),
                host: false,
                machine: Some(row.id.clone()),
                device: row.device.clone(),
                confirm: remove_confirm(&name, false, false),
            })
        };

        let is_old = !row.current
            && !team
            && !row.online
            && row
                .last_seen
                .is_some_and(|t| t > 0 && now.saturating_sub(t) >= OLD_AFTER_SECS);
        if team {
            team_ids.push(row.id.clone());
        } else if is_old {
            old.push(row.id.clone());
            if let Some(r) = remove.clone().filter(|r| r.enabled) {
                old_removes.push(r);
            }
        } else {
            yours.push(row.id.clone());
        }

        // "This Mac" beside its own name; not twice when that is its name.
        let badge = row
            .current
            .then(|| input.page.host_os.this_machine().to_string())
            .filter(|b| *b != name);
        let issues = crate::machines_health::issues(
            &crate::machines_health::Subject {
                current: row.current,
                live: row.current || live,
                os: &row.os,
                local_version,
                app_update: Some(input.app_update.as_str())
                    .filter(|v| !v.is_empty())
                    .map(|v| (v, input.app_update_ready)),
            },
            input.health.iter().find(|h| h.id == row.id),
            host.filter(|_| row.current),
        );
        let status = crate::machines_health::status_with_issues(status, &issues);
        list.push(MachinesViewMachine {
            id: row.id.clone(),
            name,
            badge,
            line,
            online: live,
            health: crate::machines_health::health_level(&issues),
            health_target: crate::machines_health::health_target(
                row.current,
                row.online,
                stopped,
                row.device_only,
                relay.is_some_and(|r| r.role == "owner" || r.role.is_empty()),
                &row.id,
            ),
            issues_title: ISSUES_TITLE.into(),
            issues,
            os: row.os.clone(),
            current: row.current,
            team,
            status,
            shared_by,
            rename,
            notice,
            notice_action,
            toggles,
            toggles_note,
            // A signed-in machine that shares nothing has no Spaces to list.
            spaces_title: if row.device_only {
                String::new()
            } else {
                "Spaces on this computer".into()
            },
            desktop,
            spaces_empty: (on.is_empty() && !row.device_only).then(|| {
                if row.online && has_desktop {
                    "No other Spaces yet.".into()
                } else if row.online {
                    "No Spaces yet.".into()
                } else {
                    "No Spaces. The computer is offline.".into()
                }
            }),
            spaces: on
                .iter()
                .map(|s| MachinesViewSpace {
                    id: s.id.clone(),
                    name: s.name.clone(),
                    os: space_os(s),
                    status: crate::spaces::sidebar::status_text(s),
                    running: running(s),
                })
                .collect(),
            new_space,
            details_title: "Details".into(),
            details,
            remove,
        });
    }

    let mut groups = vec![];
    if !yours.is_empty() {
        groups.push(MachinesViewGroup {
            id: "yours".into(),
            title: YOURS_TITLE.into(),
            collapsed: false,
            ids: yours,
            remove_all: None,
        });
    }
    if !old.is_empty() {
        let n = old_removes.len();
        groups.push(MachinesViewGroup {
            id: "old".into(),
            title: format!("Offline for 30+ days ({})", old.len()),
            collapsed: true,
            ids: old,
            remove_all: (n > 0).then(|| MachinesViewRemoveAll {
                label: "Remove old computers".into(),
                confirm: HostConfirm {
                    title: if n == 1 {
                        "Remove 1 old computer?".into()
                    } else {
                        format!("Remove {n} old computers?")
                    },
                    message: "They have been offline for 30 days or more. They leave your \
                              account; setting one up again adds it back."
                        .into(),
                    confirm_label: "Remove".into(),
                    cancel_label: "Cancel".into(),
                },
                removes: old_removes,
            }),
        });
    }
    if !team_ids.is_empty() {
        groups.push(MachinesViewGroup {
            id: "team".into(),
            title: TEAM_TITLE.into(),
            collapsed: false,
            ids: team_ids,
            remove_all: None,
        });
    }
    // List order follows the groups.
    let order: Vec<&String> = groups.iter().flat_map(|g| g.ids.iter()).collect();
    list.sort_by_key(|m| {
        order
            .iter()
            .position(|id| **id == m.id)
            .unwrap_or(usize::MAX)
    });
    let total = list.len();
    let online = list.iter().filter(|m| m.online).count();
    MachinesView {
        summary: format!(
            "{total} computer{}, {online} online",
            if total == 1 { "" } else { "s" }
        ),
        order: std::iter::once("clouds".to_string())
            .chain(groups.iter().map(|g| g.id.clone()))
            .collect(),
        groups,
        machines: list,
        clouds: input
            .clouds
            .as_ref()
            .map(crate::cloud_page::view)
            .unwrap_or_default(),
    }
}

fn s_nonempty(s: &str) -> bool {
    !s.trim().is_empty()
}

/// A new name as saved: trimmed, at most 64 characters (the relay's
/// limit); `None` when nothing is left.
pub fn clean_name(name: &str) -> Option<String> {
    crate::devices::clean_name(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::machines::DeviceIn;

    const NOW: u64 = 1_800_000_000;
    const DAY: u64 = 86_400;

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

    fn host(provide: bool, share: bool) -> HostState {
        HostState {
            configured: true,
            mode: Some("relay".into()),
            name: Some("Ada's MacBook Pro".into()),
            sharing: true,
            service_installed: true,
            service_running: true,
            service_kind: "launchd".into(),
            share_desktop: share,
            provide_spaces: provide,
            ..Default::default()
        }
    }

    fn device(id: &str, name: &str, seen: u64) -> DeviceIn {
        DeviceIn {
            id: id.into(),
            name: name.into(),
            platform: "macos".into(),
            last_seen: Some(seen),
            state: "enrolled".into(),
            ..Default::default()
        }
    }

    fn device_never_seen(id: &str, name: &str) -> DeviceIn {
        DeviceIn {
            last_seen: None,
            ..device(id, name, 0)
        }
    }

    fn relay(id: &str, role: &str, provides: Option<bool>) -> MachinesViewRelay {
        MachinesViewRelay {
            id: id.into(),
            role: role.into(),
            provides_spaces: provides,
            ..Default::default()
        }
    }

    /// The approved mockup: This Mac with two Spaces, a Mac Studio that
    /// provides one, an offline Mac, two machines offline for weeks and a
    /// team machine.
    fn mockup() -> MachinesViewInput {
        MachinesViewInput {
            health: vec![],
            app_update: String::new(),
            app_update_ready: false,
            clouds: None,
            page: MachinesPageInput {
                spaces: vec![
                    space(
                        serde_json::json!({"id": "this-mac", "name": "This Mac", "os": "macos", "status": "local"}),
                    ),
                    space(
                        serde_json::json!({"id": "local:space-cdf71481c4", "name": "space-cdf71481c4", "os": "macos", "osPrettyName": "macOS 26.5.2", "provider": "local"}),
                    ),
                    space(
                        serde_json::json!({"id": "local:space-1cef393ac1", "name": "space-1cef393ac1", "provider": "local"}),
                    ),
                    space(serde_json::json!({
                        "id": "relay:studio", "name": "cua's Mac Studio", "os": "macos",
                        "osPrettyName": "macOS 26.5.2", "status": "running", "provider": "relay"
                    })),
                    space(serde_json::json!({
                        "id": "relay:studio/xm", "name": "xm-before-linux", "osPrettyName": "Ubuntu 24.04.5 LTS",
                        "provider": "relay", "host": "studio", "hostName": "cua's Mac Studio"
                    })),
                    space(
                        serde_json::json!({"id": "relay:byoc", "name": "Cua BYOC tests", "os": "macos", "status": "suspended", "provider": "relay"}),
                    ),
                    space(
                        serde_json::json!({"id": "relay:old1", "name": "mac-mini-staging", "os": "macos", "status": "suspended", "provider": "relay"}),
                    ),
                    space(
                        serde_json::json!({"id": "relay:team", "name": "build-mini-01", "os": "macos", "status": "running", "provider": "relay"}),
                    ),
                ],
                devices: vec![
                    device("dev_byoc", "Cua BYOC tests", NOW - 9 * DAY),
                    device("dev_old1", "mac-mini-staging", NOW - 41 * DAY),
                ],
                now: NOW,
                ..Default::default()
            },
            relay: vec![
                relay("studio", "owner", Some(true)),
                relay("byoc", "owner", Some(true)),
                relay("old1", "owner", Some(false)),
                MachinesViewRelay {
                    team: Some("team-1".into()),
                    ..relay("team", "shared", Some(true))
                },
            ],
            host: Some(host(false, true)),
            about: MachinesViewAbout {
                computer_name: "Ada's MacBook Pro".into(),
                app_version: "0.9.1".into(),
                os_version: "macOS 26.5.2".into(),
            },
            rows: None,
        }
    }

    /// Rows an older host listed (merged by the web UI) draw the same page.
    #[test]
    fn rows_the_shell_listed_draw_the_same_page() {
        let input = mockup();
        let rows = machines::page_rows(&input.page);
        let given = view(&MachinesViewInput {
            health: vec![],
            app_update: String::new(),
            app_update_ready: false,
            rows: Some(rows),
            ..input.clone()
        });
        assert_eq!(given, view(&input));
    }

    fn by_id<'a>(v: &'a MachinesView, id: &str) -> &'a MachinesViewMachine {
        v.machines.iter().find(|m| m.id == id).unwrap()
    }

    #[test]
    fn the_list_groups_machines_with_one_line_each() {
        let v = view(&mockup());
        let groups: Vec<(&str, &str, bool, Vec<&str>)> = v
            .groups
            .iter()
            .map(|g| {
                (
                    g.id.as_str(),
                    g.title.as_str(),
                    g.collapsed,
                    g.ids.iter().map(String::as_str).collect(),
                )
            })
            .collect();
        assert_eq!(
            groups,
            [
                (
                    "yours",
                    "Your computers",
                    false,
                    vec!["this-mac", "studio", "byoc"]
                ),
                ("old", "Offline for 30+ days (1)", true, vec!["old1"]),
                ("team", "Team computers", false, vec!["team"]),
            ]
        );
        let lines: Vec<(&str, &str, Option<&str>)> = v
            .machines
            .iter()
            .map(|m| (m.name.as_str(), m.line.as_str(), m.badge.as_deref()))
            .collect();
        assert_eq!(
            lines,
            [
                (
                    "Ada's MacBook Pro",
                    "Desktop and 2 Spaces",
                    Some("This Mac")
                ),
                ("cua's Mac Studio", "Desktop and 1 Space", None),
                ("Cua BYOC tests", "Offline", None),
                ("mac-mini-staging", "Offline", None),
                ("build-mini-01", "Desktop shared", None),
            ]
        );
        assert_eq!(v.summary, "5 computers, 3 online");
        let all = v.groups[1].remove_all.as_ref().unwrap();
        assert_eq!(all.label, "Remove old computers");
        assert_eq!(all.removes[0].machine.as_deref(), Some("old1"));
        assert_eq!(all.removes[0].device.as_deref(), Some("dev_old1"));
    }

    /// Issue #8548: a host added by address (`cua spaces add <addr>
    /// --host`) is a computer on the page: it provides the Spaces it names,
    /// shares no desktop of its own, and New Space here opens on it.
    #[test]
    fn a_host_added_by_address_is_a_computer_that_provides_spaces() {
        let mut input = mockup();
        input.page.spaces.extend([
            space(serde_json::json!({
                "id": "direct:10.0.0.7:3211", "name": "box-linux", "os": "linux",
                "status": "running", "provider": "direct",
                "sdk": {"features": ["host_spaces"], "spacesdVersion": "0.17.2", "reachable": true}
            })),
            space(serde_json::json!({
                "id": "direct:10.0.0.7:4100", "name": "dev", "status": "suspended",
                "provider": "direct", "host": "direct:10.0.0.7:3211", "hostName": "box-linux"
            })),
        ]);
        let v = view(&input);
        let m = by_id(&v, "box-linux");
        assert_eq!(
            (m.name.as_str(), m.line.as_str(), m.online),
            ("box-linux", "1 Space", true)
        );
        // Its own record is not a desktop it shares.
        assert_eq!(m.desktop, None);
        assert_eq!(m.spaces.len(), 1);
        // It provides Spaces: New Space here opens on it.
        assert_eq!(m.new_space.on, "host:box-linux");
        assert!(m.new_space.enabled);
        // The relay has no entry for it: it is forgotten in the Spaces
        // list, where it was added, not removed from the account.
        assert_eq!(m.remove, None);
        assert_eq!(v.summary, "6 computers, 4 online");
    }

    fn with_devices() -> MachinesViewInput {
        let mut input = mockup();
        input.page.devices.extend([
            device("dev_lap", "Ana's laptop", NOW - 120),
            device("dev_away", "Away laptop", NOW - 3 * DAY),
            device("dev_stale", "Stale laptop", NOW - 41 * DAY),
        ]);
        input
    }

    #[test]
    fn a_machine_that_is_only_signed_in_is_in_the_one_list() {
        let base = with_devices();
        let shell = MachinesViewInput {
            rows: Some(machines::page_rows(&base.page)),
            ..base.clone()
        };
        for input in [base, shell] {
            let v = view(&input);
            let groups: Vec<(&str, &str, bool, Vec<&str>)> = v
                .groups
                .iter()
                .map(|g| {
                    (
                        g.id.as_str(),
                        g.title.as_str(),
                        g.collapsed,
                        g.ids.iter().map(String::as_str).collect(),
                    )
                })
                .collect();
            // No separate group: the signed-in machines sit with the others, and the
            // one that has been away for 30+ days is with the old ones.
            assert_eq!(
                groups,
                [
                    (
                        "yours",
                        "Your computers",
                        false,
                        vec!["this-mac", "studio", "byoc", "dev_lap", "dev_away"]
                    ),
                    (
                        "old",
                        "Offline for 30+ days (2)",
                        true,
                        vec!["old1", "dev_stale"]
                    ),
                    ("team", "Team computers", false, vec!["team"]),
                ]
            );
            let flat: Vec<&str> = v
                .groups
                .iter()
                .flat_map(|g| g.ids.iter().map(String::as_str))
                .collect();
            assert_eq!(
                flat,
                v.machines.iter().map(|m| m.id.as_str()).collect::<Vec<_>>()
            );
            let all = v.groups[1].remove_all.as_ref().unwrap();
            assert_eq!(all.removes.len(), 2);
            assert_eq!(all.removes[0].machine.as_deref(), Some("old1"));
            assert_eq!(all.removes[0].device.as_deref(), Some("dev_old1"));
            // The signed-in one is revoked through its sign-in.
            assert_eq!(all.removes[1].machine, None);
            assert_eq!(all.removes[1].device.as_deref(), Some("dev_stale"));
        }
    }

    #[test]
    fn a_signed_in_machine_that_shares_nothing_says_so_on_its_row() {
        let mut input = with_devices();
        input
            .page
            .devices
            .push(device_never_seen("dev_never", "Never seen"));
        let v = view(&input);
        let devs = ["dev_lap", "dev_away", "dev_stale", "dev_never"];
        for id in devs {
            let m = by_id(&v, id);
            assert_eq!(m.line, "Signed in, not sharing", "{id}");
            assert_eq!(m.status, "Signed in, not sharing", "{id}");
            // No Spaces switches on a machine that shares nothing.
            assert!(m.toggles.is_empty(), "{id}");
            assert!(!m.new_space.enabled, "{id}");
            assert_eq!(m.online, id == "dev_lap", "{id}");
            let rm = m.remove.as_ref().unwrap();
            assert_eq!(rm.label, "Revoke", "{id}");
            assert!(rm.enabled, "{id}");
            assert!(rm.device.is_some() && rm.machine.is_none(), "{id}");
        }
        assert_eq!(by_id(&v, "byoc").line, "Offline");
        assert!(v.machines.iter().all(|m| m.line != "Not set up for access"));
    }

    #[test]
    fn only_this_machine_s_switches_change_here() {
        let v = view(&mockup());
        let me = by_id(&v, "this-mac");
        let t: Vec<(&str, bool, bool)> = me
            .toggles
            .iter()
            .map(|t| (t.label.as_str(), t.on, t.editable && t.enabled))
            .collect();
        // This Mac's page has the desktop switch; the Spaces switch is a
        // Settings row.
        assert_eq!(
            t,
            [("Let other computers control this desktop", true, true)]
        );
        assert_eq!(me.toggles[0].id, "desktop");
        assert_eq!(me.toggles[0].actions, [HostActionId::HideDesktop]);
        assert_eq!(me.toggles_note, None);

        let studio = by_id(&v, "studio");
        assert!(studio.toggles.iter().all(|t| !t.editable && !t.enabled));
        assert_eq!(
            studio
                .toggles
                .iter()
                .map(|t| t.label.as_str())
                .collect::<Vec<_>>(),
            [
                "Let other computers create Spaces here",
                "Let other computers control this desktop"
            ]
        );
        assert_eq!(
            studio.toggles.iter().map(|t| t.on).collect::<Vec<_>>(),
            [true, true]
        );
        assert_eq!(
            studio.toggles_note.as_deref(),
            Some("Change this on that Mac.")
        );

        let team = by_id(&v, "team");
        assert_eq!(team.toggles.len(), 1);
        assert_eq!(
            team.toggles_note.as_deref(),
            Some("Its owner changes this on that Mac.")
        );
        assert_eq!(team.shared_by.as_deref(), Some("Shared by your team"));
        assert!(team.remove.is_none() && team.rename.is_none());

        let byoc = by_id(&v, "byoc");
        assert_eq!(byoc.notice.as_deref(), Some(OFFLINE_NOTICE));
        assert_eq!(byoc.toggles_note, None);
        assert_eq!(byoc.status, "Offline");
        assert_eq!(
            byoc.details
                .first()
                .map(|f| (f.label.as_str(), f.value.as_str())),
            Some(("Last seen", "9 days ago"))
        );
    }

    #[test]
    fn stopped_sharing_reads_as_the_switch_off_and_turning_it_on_resumes() {
        let mut input = mockup();
        input.host = Some(HostState {
            sharing: false,
            ..host(false, true)
        });
        let v = view(&input);
        let me = by_id(&v, "this-mac");
        assert!(me.toggles.iter().all(|t| !t.on && t.enabled));
        // The desktop setting is already on: turning it on resumes sharing.
        assert_eq!(me.toggles[0].actions, [HostActionId::ResumeSharing]);
        // One status everywhere: Not sharing, never "Online".
        assert_eq!(me.status, machines::NOT_SHARING);
        assert_eq!(me.line, machines::NOT_SHARING);
        assert!(!me.online);
        assert_eq!(me.notice, None);
    }

    #[test]
    fn the_desktop_switch_is_off_by_default_and_each_way_has_its_action() {
        let me = |h: HostState| {
            let mut input = mockup();
            input.host = Some(h);
            by_id(&view(&input), "this-mac").toggles[0].clone()
        };
        // Spaces on, desktop off (the default setup): off, no error, no hint.
        let t = me(HostState {
            share_desktop: false,
            provide_spaces: true,
            ..host(false, true)
        });
        assert!(!t.on && t.enabled && t.editable);
        assert_eq!(t.actions, [HostActionId::ShareDesktop]);
        // Both off: still just a switch that turns the desktop on.
        let t = me(HostState {
            share_desktop: false,
            provide_spaces: false,
            sharing: false,
            ..host(false, false)
        });
        assert!(!t.on && t.enabled);
        assert_eq!(
            t.actions,
            [HostActionId::ShareDesktop, HostActionId::ResumeSharing]
        );
        // On: turning it off hides the desktop (Spaces keep running).
        let t = me(host(true, true));
        assert!(t.on);
        assert_eq!(t.actions, [HostActionId::HideDesktop]);
    }

    #[test]
    fn one_status_drives_the_header_the_list_and_the_issue() {
        let mut input = mockup();
        // Set up and sharing, but the service is down.
        input.host = Some(HostState {
            service_installed: true,
            service_running: false,
            ..host(true, true)
        });
        let v = view(&input);
        let me = by_id(&v, "this-mac");
        assert_eq!(me.status, SERVICE_STOPPED);
        assert_eq!(me.line, SERVICE_STOPPED);
        assert!(!me.online);
        assert_eq!(me.health, "fail");
        let issue = me.issues.iter().find(|i| i.id == "service").unwrap();
        assert_eq!(issue.action.as_ref().unwrap().label, "Restart service");
        assert!(issue.text.contains("other computers"));
        // Nothing to share: the stopped service is expected, so no issue.
        input.host = Some(HostState {
            service_installed: true,
            service_running: false,
            sharing: false,
            share_desktop: false,
            provide_spaces: false,
            ..host(false, false)
        });
        let v = view(&input);
        let me = by_id(&v, "this-mac");
        assert_eq!(me.status, machines::NOT_SHARING);
        assert!(me.issues.iter().all(|i| i.id != "service"));
    }

    #[test]
    fn before_setup_a_switch_opens_the_setup_form() {
        let mut input = mockup();
        input.host = Some(HostState::default());
        let v = view(&input);
        let me = by_id(&v, "this-mac");
        assert_eq!(
            me.toggles
                .iter()
                .map(|t| t.setup.as_deref())
                .collect::<Vec<_>>(),
            [Some("desktop")]
        );
        assert_eq!(
            me.toggles[0].label,
            "Let other computers control this desktop"
        );
        assert!(me.remove.is_none() && me.rename.is_none());
        assert_eq!(me.name, "Ada's MacBook Pro");
    }

    #[test]
    fn space_rows_link_to_the_space_and_new_space_here_chooses_the_machine() {
        let v = view(&mockup());
        let me = by_id(&v, "this-mac");
        assert_eq!(
            me.spaces
                .iter()
                .map(|s| (s.id.as_str(), s.os.as_str(), s.status.as_str()))
                .collect::<Vec<_>>(),
            [
                ("local:space-cdf71481c4", "macOS 26.5.2", "Running"),
                ("local:space-1cef393ac1", "Linux", "Running"),
            ]
        );
        assert_eq!(me.new_space.on, "local");
        assert!(me.new_space.enabled);
        let studio = by_id(&v, "studio");
        assert_eq!(studio.spaces[0].id, "relay:studio/xm");
        assert_eq!(studio.spaces[0].os, "Ubuntu 24.04.5 LTS");
        assert_eq!(studio.new_space.on, "host:studio");
        assert!(studio.new_space.enabled);
        let byoc = by_id(&v, "byoc");
        assert!(!byoc.new_space.enabled);
        assert_eq!(
            byoc.spaces_empty.as_deref(),
            Some("No Spaces. The computer is offline.")
        );
        assert!(by_id(&v, "team").new_space.enabled);
    }

    /// A machine that shares its desktop lists it first, with Open; one
    /// that does not, or is offline, shows no row. The desktop is not one of
    /// the Spaces counted: the machine's line and Space list leave it out.
    #[test]
    fn a_shared_desktop_is_the_first_row_and_is_not_counted() {
        let v = view(&mockup());
        let studio = by_id(&v, "studio");
        let d = studio.desktop.as_ref().unwrap();
        assert_eq!(
            (d.id.as_str(), d.label.as_str()),
            ("relay:studio", "Desktop")
        );
        assert!(!d.name.is_empty() && !d.status.is_empty());
        assert!(studio.spaces.iter().all(|s| s.id != d.id));
        assert!(studio.line.contains("1 Space"), "{}", studio.line);
        // Offline machines show none.
        assert!(by_id(&v, "byoc").desktop.is_none());
    }

    fn view_of(
        spaces: Vec<serde_json::Value>,
        relay_rows: Vec<MachinesViewRelay>,
        host: Option<HostState>,
    ) -> MachinesView {
        view(&MachinesViewInput {
            page: MachinesPageInput {
                spaces: spaces.into_iter().map(space).collect(),
                now: NOW,
                ..Default::default()
            },
            relay: relay_rows,
            host,
            ..Default::default()
        })
    }

    fn relay_desktop(id: &str, features: &[&str]) -> serde_json::Value {
        serde_json::json!({
            "id": format!("relay:{id}"), "name": id, "os": "macos",
            "status": "running", "provider": "relay",
            "sdk": {"features": features, "spacesdVersion": "", "reachable": true}
        })
    }

    fn relay_hosted(id: &str, n: u32, status: &str) -> serde_json::Value {
        serde_json::json!({
            "id": format!("relay:{id}/space-{n}"), "name": format!("s{n}"),
            "status": status, "provider": "relay", "host": id
        })
    }

    fn this_mac(status: &str) -> serde_json::Value {
        serde_json::json!({"id": "this-mac", "name": "This Mac", "os": "macos", "status": status})
    }

    fn local(n: u32, status: &str) -> serde_json::Value {
        serde_json::json!({"id": format!("local:s{n}"), "name": format!("s{n}"), "status": status, "provider": "local"})
    }

    #[test]
    fn a_machine_sharing_only_its_desktop_lists_it_alone() {
        let v = view_of(
            vec![relay_desktop("m1", &["desktop_stream"])],
            vec![relay("m1", "owner", Some(true))],
            None,
        );
        let m = by_id(&v, "m1");
        assert_eq!(m.line, "Desktop shared");
        let d = m.desktop.as_ref().unwrap();
        assert_eq!((d.label.as_str(), d.id.as_str()), ("Desktop", "relay:m1"));
        assert!(m.spaces.is_empty());
        assert_eq!(m.spaces_empty.as_deref(), Some("No other Spaces yet."));
    }

    #[test]
    fn a_machine_sharing_its_desktop_and_spaces_counts_all_of_them() {
        let v = view_of(
            vec![
                relay_desktop("m1", &["desktop_stream"]),
                relay_hosted("m1", 1, "running"),
            ],
            vec![relay("m1", "owner", Some(true))],
            None,
        );
        let m = by_id(&v, "m1");
        assert_eq!(m.line, "Desktop and 1 Space");
        assert!(m.desktop.is_some());
        assert_eq!(m.spaces.len(), 1);
        let v = view_of(
            vec![
                this_mac("local"),
                local(1, "running"),
                local(2, "suspended"),
            ],
            vec![],
            Some(host(true, true)),
        );
        assert_eq!(by_id(&v, "this-mac").line, "Desktop and 2 Spaces");
    }

    #[test]
    fn a_machine_providing_only_spaces_keeps_the_sandbox_line() {
        let v = view_of(
            vec![
                relay_desktop("m1", &["host_spaces"]),
                relay_hosted("m1", 1, "running"),
            ],
            vec![relay("m1", "owner", Some(true))],
            None,
        );
        let m = by_id(&v, "m1");
        assert_eq!(m.line, "1 Space running");
        assert!(m.desktop.is_none() && m.spaces_empty.is_none());
        let v = view_of(vec![this_mac("local")], vec![], Some(host(true, false)));
        assert_eq!(by_id(&v, "this-mac").line, "Ready for Spaces");
    }

    /// The page rows get no host settings, so for this machine a host set
    /// to provide Spaces only still reads "Desktop shared" in the row
    /// label while the view's line follows the host.
    #[test]
    fn this_machines_row_label_is_weaker_than_the_view_line() {
        let input = MachinesViewInput {
            page: MachinesPageInput {
                spaces: vec![space(this_mac("local"))],
                now: NOW,
                ..Default::default()
            },
            host: Some(host(true, false)),
            ..Default::default()
        };
        assert_eq!(
            machines::page_rows(&input.page)[0].spaces_label,
            "Desktop shared"
        );
        assert_eq!(by_id(&view(&input), "this-mac").line, "Ready for Spaces");
    }

    #[test]
    fn details_and_remove_from_account() {
        let v = view(&mockup());
        let facts = |id: &str| -> Vec<(String, String)> {
            by_id(&v, id)
                .details
                .iter()
                .map(|f| (f.label.clone(), f.value.clone()))
                .collect()
        };
        let pair = |a: &str, b: &str| (a.to_string(), b.to_string());
        assert_eq!(
            facts("this-mac"),
            [
                pair("OS", "macOS 26.5.2"),
                pair("App", "0.9.1"),
                pair("Connection", "via Cua relay"),
                pair("Service", "Running"),
            ]
        );
        assert_eq!(
            facts("byoc"),
            [
                pair("Last seen", "9 days ago"),
                pair("OS", "macOS"),
                pair("Connection", "via Cua relay"),
                pair("Service", "Not reachable"),
            ]
        );
        let me = by_id(&v, "this-mac").remove.clone().unwrap();
        assert!(me.host && me.enabled);
        assert_eq!(me.label, "Remove from account");
        assert_eq!(
            me.confirm.title,
            "Remove \u{201c}Ada's MacBook Pro\u{201d} from your account?"
        );
        // Another machine leaves the relay while it is offline; online, it
        // says where to remove it.
        let byoc = by_id(&v, "byoc").remove.clone().unwrap();
        assert!(byoc.enabled && !byoc.host);
        assert_eq!(byoc.machine.as_deref(), Some("byoc"));
        assert_eq!(byoc.device.as_deref(), Some("dev_byoc"));
        let studio = by_id(&v, "studio").remove.clone().unwrap();
        assert!(!studio.enabled);
        assert!(studio.help.unwrap().contains("that Mac"));
        // Rename saves on the host, the relay machine or the device.
        assert_eq!(
            by_id(&v, "this-mac")
                .rename
                .as_ref()
                .map(|r| r.target.as_str()),
            Some("host")
        );
        assert_eq!(
            by_id(&v, "studio")
                .rename
                .as_ref()
                .map(|r| r.target.as_str()),
            Some("machine")
        );
    }

    /// CUA-1617's machine: online, its owner stopped sharing it.
    #[test]
    fn a_machine_that_stopped_sharing_reads_not_sharing_no_spaces() {
        let input = MachinesViewInput {
            health: vec![],
            app_update: String::new(),
            app_update_ready: false,
            page: MachinesPageInput {
                spaces: vec![space(serde_json::json!({
                    "id": "relay:b695", "name": "Adas-MacBook-Pro-2.local", "os": "macos",
                    "status": "suspended", "provider": "relay",
                    "sdk": {"features": [], "spacesdVersion": "", "reachable": false,
                            "error": "unauthenticated: Adas-MacBook-Pro-2.local stopped sharing: ask its owner"}
                }))],
                now: NOW,
                ..Default::default()
            },
            ..Default::default()
        };
        let v = view(&input);
        let m = by_id(&v, "b695");
        assert_eq!(m.line, "Not sharing");
        assert_eq!(m.status, "Not sharing");
        assert!(!m.online);
        assert!(!m.new_space.enabled);
    }

    #[test]
    fn ago_reads_plainly() {
        assert_eq!(ago(NOW - 30, NOW), "just now");
        assert_eq!(ago(NOW - 60, NOW), "1 minute ago");
        assert_eq!(ago(NOW - 2 * 3600, NOW), "2 hours ago");
        assert_eq!(ago(NOW - DAY, NOW), "1 day ago");
    }

    #[test]
    fn the_clouds_come_first_in_the_list_so_a_long_machine_list_never_hides_them() {
        let v = view(&mockup());
        let groups: Vec<&str> = v.groups.iter().map(|g| g.id.as_str()).collect();
        assert_eq!(v.order[0], "clouds");
        assert_eq!(v.order[1..], groups);
    }
}
