// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The main window: the sidebar (This machine, then one section per
//! location), search, the selection fallback, and the selected Space's
//! detail (facts, whether it streams, what Delete means).

use crate::host::THIS_MACHINE_ID;
use crate::message::Msg;
use crate::model::{
    PowerControl, Space, SpaceProvider, SpaceStatus, arch_label, emulation_warning, normalize_arch,
};
use serde::{Deserialize, Serialize};

/// Section title codes, in order: "This Mac", "Connected", "My computers".
pub const SECTION_ORDER: [&str; 3] = [
    "spaces.sidebar.section.this_mac",
    "spaces.sidebar.section.connected",
    "spaces.sidebar.section.my_computers",
];

fn section_of(p: Option<SpaceProvider>) -> &'static str {
    match p.unwrap_or(SpaceProvider::Direct) {
        SpaceProvider::Local => SECTION_ORDER[0],
        SpaceProvider::Direct => SECTION_ORDER[1],
        SpaceProvider::Relay => SECTION_ORDER[2],
    }
}

/// The English of the status and power codes below, for the notch labels
/// and the detail's facts and toolbar, which still carry text (they move to
/// codes with their own surfaces). The shells' catalogs hold the same text
/// under the same keys.
fn english(m: &Msg) -> String {
    let text = match m.code.as_str() {
        "spaces.status.failed" => "Failed",
        "spaces.status.cancelling" => "Cancelling\u{2026}",
        "spaces.status.this_mac" => "This Mac",
        "spaces.status.running" => "Running",
        "spaces.status.local" => "Local",
        "spaces.status.approval" => "Needs approval",
        "spaces.status.suspended" => "Suspended",
        "spaces.status.starting" => "Starting",
        "spaces.status.deleting" => "Deleting\u{2026}",
        "spaces.status.stopped" => "Stopped",
        "spaces.status.stopped_reason" => {
            return format!(
                "Stopped: {}",
                m.vars.get("reason").map_or("", String::as_str)
            );
        }
        "spaces.status.suspending" => "Suspending\u{2026}",
        "spaces.status.resuming" => "Resuming\u{2026}",
        "spaces.status.turning_off" => "Turning off\u{2026}",
        "spaces.status.turning_on" => "Turning on\u{2026}",
        "spaces.power.suspend" => "Suspend",
        "spaces.power.resume" => "Resume",
        "spaces.power.turn_off" => "Turn off",
        "spaces.power.turn_on" => "Turn on",
        other => other,
    };
    text.into()
}

fn status_code(status: SpaceStatus) -> &'static str {
    match status {
        SpaceStatus::Local => "spaces.status.local",
        SpaceStatus::Running => "spaces.status.running",
        SpaceStatus::Approval => "spaces.status.approval",
        SpaceStatus::Suspended => "spaces.status.suspended",
        SpaceStatus::Provisioning => "spaces.status.starting",
        SpaceStatus::Deleting => "spaces.status.deleting",
    }
}

/// The status word for a Space row (`spaces.status.*`).
pub fn status_msg(space: &Space) -> Msg {
    if space.progress.as_ref().is_some_and(|p| p.error.is_some()) {
        return Msg::new("spaces.status.failed");
    }
    if space.progress.as_ref().is_some_and(|p| p.cancelling) {
        return Msg::new("spaces.status.cancelling");
    }
    // This machine is always usable here; its dot says whether it is
    // shared for access, its detail line says how.
    if space.id == THIS_MACHINE_ID {
        return Msg::new("spaces.status.this_mac");
    }
    if space.status != SpaceStatus::Deleting
        && let Some(power) = &space.power
    {
        if let Some(on) = power.turning_on {
            return power_verb(power.control, on);
        }
        if power.off && space.status == SpaceStatus::Suspended {
            return super::off_msg(power);
        }
    }
    Msg::new(status_code(space.status))
}

/// [`status_msg`] as English, for the surfaces that still carry text.
pub fn status_text(space: &Space) -> String {
    english(&status_msg(space))
}

/// The power button's SF Symbol.
pub const POWER_SYMBOL: &str = "power";

/// "Suspending…", "Resuming…", "Turning off…", "Turning on…".
pub fn power_verb(control: PowerControl, on: bool) -> Msg {
    Msg::new(match (control, on) {
        (PowerControl::Suspend, false) => "spaces.status.suspending",
        (PowerControl::Suspend, true) => "spaces.status.resuming",
        (PowerControl::Stop, false) => "spaces.status.turning_off",
        (PowerControl::Stop, true) => "spaces.status.turning_on",
    })
}

/// The power button next to Delete, on every Space row and in the Space's
/// toolbar, for a Space whose provider can turn it off and on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PowerButton {
    /// SF Symbol ([`POWER_SYMBOL`]).
    pub symbol: String,
    /// Tooltip and accessibility label: "Suspend", "Resume", "Turn off" or
    /// "Turn on" (`spaces.power.*`); while it runs, "Suspending…" and the
    /// like (`spaces.status.*`).
    pub help: Msg,
    /// A press turns it on (else off): the shell's SDK call.
    pub turn_on: bool,
    /// It can be pressed (not while an action runs).
    pub enabled: bool,
    /// An action runs: a spinner shows in its place.
    pub busy: bool,
}

/// The power button of `space`, when it has one: not for this machine, a
/// Space being created or deleted, or one whose provider cannot.
pub fn power_button(space: &Space) -> Option<PowerButton> {
    let power = space.power.as_ref()?;
    if space.id == THIS_MACHINE_ID
        || space.progress.is_some()
        || space.status == SpaceStatus::Deleting
    {
        return None;
    }
    let busy = power.turning_on.is_some();
    let turn_on = power.turning_on.unwrap_or(power.off);
    let help = if busy {
        power_verb(power.control, turn_on)
    } else {
        Msg::new(match (power.control, turn_on) {
            (PowerControl::Suspend, false) => "spaces.power.suspend",
            (PowerControl::Suspend, true) => "spaces.power.resume",
            (PowerControl::Stop, false) => "spaces.power.turn_off",
            (PowerControl::Stop, true) => "spaces.power.turn_on",
        })
    };
    Some(PowerButton {
        symbol: POWER_SYMBOL.into(),
        help,
        turn_on,
        enabled: !busy,
        busy,
    })
}

/// Why the Space's last power action failed, shown inline.
pub fn power_error(space: &Space) -> Option<String> {
    power_button(space)?;
    space.power.as_ref()?.error.clone()
}

/// Where a Space runs, in words.
pub fn location_text(space: &Space) -> &'static str {
    if space.id == THIS_MACHINE_ID {
        return "This Mac";
    }
    match space.provider.unwrap_or(SpaceProvider::Direct) {
        SpaceProvider::Local => "This Mac",
        SpaceProvider::Direct => "By address",
        SpaceProvider::Relay => "Relay",
    }
}

/// Spaces cua did not create (by address, relay) are only removed from the
/// list; deleting leaves the machine alone.
///
/// A Space one of your machines provides (it names its `host`) was created
/// by cua there, so deleting it deletes it on that machine. A Space in your
/// cloud is deleted through the records of the device that created it.
pub fn added_by_address(space: &Space) -> bool {
    match space.provider {
        Some(SpaceProvider::Direct) => true,
        Some(SpaceProvider::Relay) => {
            space.host.as_deref().is_none_or(str::is_empty) && !in_your_cloud(space)
        }
        _ => false,
    }
}

/// A Space in your cloud (AWS, Google Cloud, Hetzner, Modal).
pub fn in_your_cloud(space: &Space) -> bool {
    space.cloud.as_deref().is_some_and(|c| !c.is_empty())
}

/// One sidebar row: one line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SidebarRow {
    /// Space id.
    pub id: String,
    /// Name.
    pub name: String,
    /// The Space's OS icon id ([`crate::notch::os_icon`], the same mark the
    /// notch tiles use), before the name.
    pub os_icon: String,
    /// Status (the dot).
    pub status: SpaceStatus,
    /// Status word (the dot's accessibility label).
    pub status_text: Msg,
    /// Tooltip.
    pub detail: String,
    /// Drawn at reduced opacity.
    pub dim: bool,
    /// Selected.
    pub selected: bool,
    /// While it is being created: overall progress in thousandths (a ring).
    pub progress: Option<u32>,
    /// Short text after the name: the percentage while it is being
    /// created, the error when the create failed.
    pub trailing: Option<String>,
    /// A Space one of your machines provides, drawn nested under that
    /// machine's row (the row before it).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub nested: bool,
    /// The power button (next to Delete), for a Space whose provider can
    /// turn it off and on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub power: Option<PowerButton>,
    /// Where a Space in your cloud runs ("AWS · us-west-2"), secondary
    /// text after the name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub place: Option<String>,
}

/// A titled group of rows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SidebarSection {
    /// "This Mac", "Connected", "My computers"
    /// (`spaces.sidebar.section.*`).
    pub title: Msg,
    /// Rows.
    pub rows: Vec<SidebarRow>,
}

/// The sidebar.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SidebarView {
    /// The "This machine" row, when it matches the search.
    pub this_machine: Option<SidebarRow>,
    /// Location sections, in [`SECTION_ORDER`].
    pub sections: Vec<SidebarSection>,
    /// The effective selection (falls back to the first Space).
    pub selected_id: Option<String>,
    /// "No matches" / "No Spaces yet" when nothing is listed
    /// (`spaces.sidebar.*`).
    pub empty_text: Option<Msg>,
}

fn row(space: &Space, selected: Option<&str>) -> SidebarRow {
    SidebarRow {
        id: space.id.clone(),
        name: space.name.clone(),
        os_icon: crate::notch::os_icon(space.os, space.os_name.as_deref()).into(),
        status: space.status,
        status_text: status_msg(space),
        detail: space.detail.clone(),
        dim: space.id != THIS_MACHINE_ID && !space.status.is_live(),
        selected: selected == Some(space.id.as_str()),
        progress: space
            .progress
            .as_ref()
            .filter(|p| p.error.is_none())
            .map(|p| p.permille),
        // Why a create failed, else why turning it off or on failed.
        trailing: space
            .progress
            .as_ref()
            .map(|p| match &p.error {
                Some(e) => e.clone(),
                None => percent(p.permille),
            })
            .or_else(|| power_error(space)),
        nested: false,
        power: power_button(space),
        place: space
            .cloud_place
            .clone()
            .filter(|_| in_your_cloud(space) && space.progress.is_none()),
    }
}

/// Rows of one section with every Space a machine provides right after
/// that machine, nested; one whose machine is not listed stays a plain row
/// (its detail names the machine).
fn nest_under_hosts(spaces: Vec<&Space>, selected: Option<&str>) -> Vec<SidebarRow> {
    fn host_of(s: &Space) -> Option<&str> {
        s.host.as_deref().filter(|h| !h.is_empty())
    }
    // Resolve each hosted child to a single listed host so duplicates never
    // appear if two direct hosts share a display name. Prefer exact `space.id`
    // (or `relay:<id>`) matches before falling back to `direct_host_id`.
    let owner_of = |c: &Space| -> Option<&str> {
        let host = host_of(c)?;
        spaces
            .iter()
            .find(|m| {
                host_of(m).is_none()
                    && (m.id.strip_prefix("relay:") == Some(host)
                        || (crate::machines::is_direct_host(m) && m.id == host))
            })
            .or_else(|| {
                spaces
                    .iter()
                    .find(|m| crate::machines::direct_host_id(m) == Some(host))
            })
            .map(|m| m.id.as_str())
    };
    let mut out = Vec::with_capacity(spaces.len());
    for s in spaces.iter().filter(|s| owner_of(s).is_none()) {
        out.push(row(s, selected));
        if host_of(s).is_none()
            && (s.id.starts_with("relay:") || crate::machines::is_direct_host(s))
        {
            for child in spaces.iter().filter(|c| owner_of(c) == Some(s.id.as_str())) {
                let mut r = row(child, selected);
                r.nested = true;
                out.push(r);
            }
        }
    }
    out
}

/// Thousandths as a whole percentage ("42%").
pub fn percent(permille: u32) -> String {
    format!("{}%", permille.min(1000) / 10)
}

/// The selection the window shows: the chosen id if it still exists, else
/// the first Space that is not this machine (none: the empty home).
pub fn effective_selection<'a>(spaces: &'a [Space], selected_id: &str) -> Option<&'a Space> {
    spaces
        .iter()
        .find(|s| s.id == selected_id)
        .or_else(|| spaces.iter().find(|s| s.id != THIS_MACHINE_ID))
}

/// Whether a search `query` keeps a row with these `fields` (a Space's
/// name, detail and id): an empty query keeps every row, else any field
/// holds the trimmed query, ignoring case. The sidebar's search and the
/// web UI's Spaces filter box both use it.
pub fn matches(query: &str, fields: &[&str]) -> bool {
    let needle = query.trim().to_lowercase();
    needle.is_empty() || fields.iter().any(|f| f.to_lowercase().contains(&needle))
}

/// Builds the sidebar for `spaces` filtered by `query`.
pub fn sidebar(spaces: &[Space], query: &str, selected_id: &str) -> SidebarView {
    let visible: Vec<&Space> = spaces
        .iter()
        .filter(|s| matches(query, &[&s.name, &s.detail, &s.id]))
        .collect();
    let selected = effective_selection(spaces, selected_id).map(|s| s.id.clone());
    let sel = selected.as_deref();
    let this_machine = visible
        .iter()
        .find(|s| s.id == THIS_MACHINE_ID)
        .map(|s| row(s, sel));
    let sections: Vec<SidebarSection> = SECTION_ORDER
        .iter()
        .filter_map(|title| {
            let rows = nest_under_hosts(
                visible
                    .iter()
                    .copied()
                    .filter(|s| s.id != THIS_MACHINE_ID && section_of(s.provider) == *title)
                    .collect(),
                sel,
            );
            (!rows.is_empty()).then(|| SidebarSection {
                title: Msg::new(title),
                rows,
            })
        })
        .collect();
    let empty_text = sections.is_empty().then(|| {
        Msg::new(if query.trim().is_empty() {
            "spaces.sidebar.empty"
        } else {
            "spaces.sidebar.no_matches"
        })
    });
    SidebarView {
        this_machine,
        sections,
        selected_id: selected,
        empty_text,
    }
}

/// One label and value of the detail list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fact {
    /// Label.
    pub label: String,
    /// Value.
    pub value: String,
    /// A copy button after the value (the Space's identifier and image).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copy: Option<FactCopy>,
    /// The tooltip: the full value (and an image's digest).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub help: Option<String>,
    /// A warning symbol after the value, with its tooltip: a local Space
    /// emulating another architecture.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<FactWarning>,
}

/// A fact's warning: an icon after the value and its tooltip.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FactWarning {
    /// SF Symbol ([`WARNING_SYMBOL`]).
    pub symbol: String,
    /// Tooltip and accessibility label.
    pub help: String,
}

pub use crate::model::WARNING_SYMBOL;

/// A fact's copy button: an icon button that puts `text` on the pasteboard,
/// then shows `done_symbol` and `done_help` for `confirm_ms`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FactCopy {
    /// What is copied (the full value).
    pub text: String,
    /// SF Symbol (`doc.on.doc`).
    pub symbol: String,
    /// Tooltip and accessibility label ("Copy").
    pub help: String,
    /// The symbol while confirming (`checkmark`).
    pub done_symbol: String,
    /// The tooltip while confirming ("Copied").
    pub done_help: String,
    /// How long the confirmation shows, in milliseconds.
    pub confirm_ms: u32,
}

/// The copy button for `text`.
pub fn fact_copy(text: &str) -> FactCopy {
    FactCopy {
        text: text.into(),
        symbol: "doc.on.doc".into(),
        help: "Copy".into(),
        done_symbol: "checkmark".into(),
        done_help: "Copied".into(),
        confirm_ms: 1_500,
    }
}

/// The selected Space's detail.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpaceDetail {
    /// Space id.
    pub id: String,
    /// Title.
    pub title: String,
    /// Status, Image, System, Memory, Storage, Identifier (each when known).
    pub facts: Vec<Fact>,
    /// The host machine itself.
    pub is_host: bool,
    /// The Stream / Agents / Teleport sections show.
    pub show_sections: bool,
    /// Streaming is possible (toolbar PiP and Stream).
    pub can_stream: bool,
    /// Placeholder over the preview until a frame arrives.
    pub preview_text: String,
    /// While it is being created: overall progress in thousandths (the
    /// preview's ring).
    pub progress: Option<u32>,
    /// Under the bar while it downloads: "4.2 of 22.1 GB · 85 MB/s · about
    /// 4 min".
    #[serde(default)]
    pub progress_text: Option<String>,
    /// "Remove" (added by address) or "Delete Space".
    pub delete_label: String,
    /// Removing only forgets it.
    pub remove_only: bool,
    /// Toolbar buttons, in order (none for this machine).
    pub actions: Vec<DetailAction>,
    /// What Delete asks first.
    pub confirm: DeleteConfirm,
    /// The sections under the facts, in order (Stream, Agents, Teleport).
    pub sections: Vec<String>,
    /// Why turning it off or on failed, shown inline under the preview.
    #[serde(default)]
    pub power_error: Option<String>,
    /// Signed in, but this device is not enrolled: a machine reached
    /// through the relay is listed with its Connect greyed out under this
    /// line and its one action ([`detail_for`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access: Option<crate::devices::MachineAccessNotice>,
    /// One of your machines that does not share its desktop: the line
    /// shown in place of its desktop, Stream, Agents and Teleport
    /// ([`desktop_note`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desktop_note: Option<String>,
    /// With [`Self::desktop_note`], when the machine provides Spaces:
    /// "New Space on <name>…", which opens New Space on it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_space: Option<NewSpaceOn>,
}

/// "New Space on <machine>…": New Space with "Run on" set to that machine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewSpaceOn {
    /// The button's label.
    pub label: String,
    /// The "Run on" entry it picks (`host:<machine id>`; the wizard's
    /// `ChoosePlacement`).
    pub on: String,
}

/// spacesd's feature for a machine that provides Spaces.
pub const HOST_SPACES_FEATURE: &str = "host_spaces";

/// One of your machines itself, reached through the relay or as a direct
/// host advertising `host_spaces`: not a Space it provides and not a Space
/// in your cloud.
pub fn is_your_machine(space: &Space) -> bool {
    (space.id.starts_with("relay:")
        && space.host.as_deref().is_none_or(str::is_empty)
        && !in_your_cloud(space))
        || crate::machines::is_direct_host(space)
}

/// Whether one of your machines shares its own desktop, when it said so:
/// it answered with its features, and a machine that does not share its
/// desktop reports the desktop's features unsupported to you (cua-spacesd
/// with `share_desktop` off). `None` when it is not one of your machines
/// or has not answered (an older cua-spacesd always reports them, so it
/// counts as sharing, as before).
pub fn shares_desktop(space: &Space) -> Option<bool> {
    let sdk = space.sdk.as_ref()?;
    if !is_your_machine(space) || !sdk.reachable || sdk.features.is_empty() {
        return None;
    }
    Some(super::has_feature(space, super::feature::DESKTOP_STREAM))
}

/// The line in place of a machine's desktop when it does not share it:
/// that you can still create Spaces on it, or that it shares neither.
pub fn desktop_note(space: &Space) -> Option<String> {
    if shares_desktop(space)? {
        return None;
    }
    let name = &space.name;
    Some(if super::has_feature(space, HOST_SPACES_FEATURE) {
        format!("{name} isn\u{2019}t sharing its desktop. You can still create Spaces on it.")
    } else {
        format!("{name} isn\u{2019}t sharing its desktop or Spaces.")
    })
}

/// The line in place of this machine's own desktop on its page: it is
/// the screen in front of you, so it is never streamed here, and it is
/// seen from your other devices.
pub fn host_desktop_note(os: crate::model::SpaceOs) -> String {
    format!(
        "This is {}\u{2019}s own screen, so it isn\u{2019}t shown here. \
         Your other machines see and control it while you let them use it.",
        os.this_machine_lower()
    )
}

/// The roster without this machine's own relay entry
/// (`relay:<this_machine_id>`, listed once it shares its desktop or
/// provides Spaces): this machine has its own place ("This machine"), not
/// one under "My machines". Matched by this install's relay machine id,
/// never by name, so another machine of the same name stays; the Spaces it
/// provides stay too.
pub fn without_this_relay_machine(spaces: &[Space], this_machine_id: Option<&str>) -> Vec<Space> {
    let Some(own) = this_machine_id
        .filter(|id| !id.is_empty())
        .map(|id| format!("relay:{id}"))
    else {
        return spaces.to_vec();
    };
    spaces.iter().filter(|s| s.id != own).cloned().collect()
}

/// The Spaces one of your machines provides, as sidebar rows (its detail
/// lists them under New Space).
pub fn hosted_rows(spaces: &[Space], machine_space_id: &str, selected_id: &str) -> Vec<SidebarRow> {
    let is_direct = machine_space_id.starts_with("direct:");
    let (primary, alias) = match machine_space_id.strip_prefix("relay:") {
        Some(id) => (id, None),
        None if is_direct => {
            let alias = spaces
                .iter()
                .find(|s| s.id == machine_space_id)
                .and_then(crate::machines::direct_host_id);
            (machine_space_id, alias)
        }
        None => return vec![],
    };
    spaces
        .iter()
        .filter(|s| {
            let host = s.host.as_deref();
            if host != Some(primary) && !alias.is_some_and(|a| host == Some(a)) {
                return false;
            }
            if is_direct {
                host == Some(primary)
                    || !matches!(
                        s.provider,
                        Some(SpaceProvider::Relay | SpaceProvider::Local)
                    )
            } else {
                s.provider != Some(SpaceProvider::Direct)
            }
        })
        .map(|s| row(s, Some(selected_id)))
        .collect()
}

/// What a toolbar button does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DetailActionId {
    /// "Teleport an app…" into the Space.
    Teleport,
    /// The desktop in a picture-in-picture panel.
    Pip,
    /// "Share": let another cua.ai account watch or edit the Space.
    Share,
    /// Turn it off or on (the power button, next to Delete).
    Power,
    /// Delete (or remove from the list).
    Delete,
    /// The desktop in its own window.
    Open,
    /// Stop a create that is still running and remove what it made.
    Cancel,
}

/// A toolbar button.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetailAction {
    /// What it does.
    pub id: DetailActionId,
    /// Label.
    pub label: String,
    /// SF Symbol (icon buttons).
    pub symbol: Option<String>,
    /// Tooltip.
    pub help: String,
    /// Enabled.
    pub enabled: bool,
    /// Drawn as destructive.
    pub destructive: bool,
    /// The prominent one.
    pub primary: bool,
    /// Its action runs: a spinner in place of the icon.
    #[serde(default)]
    pub busy: bool,
}

/// The question Delete asks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeleteConfirm {
    /// "Delete Brave Otter?"
    pub title: String,
    /// What it means, one line.
    pub message: String,
    /// The destructive button.
    pub confirm_label: String,
    /// The destructive button can be pressed (a Space in your cloud that
    /// another device created cannot be deleted from here).
    pub confirm_enabled: bool,
    /// Why not, beside the disabled button.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disabled_reason: Option<String>,
    /// For a Space in your cloud: "Remove from List", which forgets it
    /// and keeps it running there (`remove_space`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remove_label: Option<String>,
    /// "Keep" (or "Cancel" beside Remove from List).
    pub cancel_label: String,
}

/// The one teleport icon: the toolbar's "Teleport an app", the drop well
/// and every other teleport affordance.
pub const TELEPORT_SYMBOL: &str = "arrow.down.circle";
/// The same icon while something is dragged over a drop target.
pub const TELEPORT_SYMBOL_ACTIVE: &str = "arrow.down.circle.fill";

/// The words of a Space's sections: Stream, Agents, Teleport. The same in
/// every Space; states the shells show while a section loads, is empty or
/// failed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DetailCopy {
    /// "Looking for this Space's windows…"
    pub stream_loading: String,
    /// "No open windows in this Space yet."
    pub stream_empty: String,
    /// When the window list could not be read.
    pub stream_failed: String,
    /// When a filter hides every window.
    pub stream_no_match: String,
    /// "Looking for this Space's agents…"
    pub agents_loading: String,
    /// "No agents have been started in this Space."
    pub agents_empty: String,
    /// When the runs could not be read (not the same as none).
    pub agents_failed: String,
    /// When a filter hides every run.
    pub agents_no_match: String,
    /// The drop well's caption.
    pub drop_caption: String,
    /// "Send file…"
    pub send_file: String,
    /// "Teleport an app…"
    pub teleport_app: String,
    /// The teleport icon ([`TELEPORT_SYMBOL`]).
    pub teleport_symbol: String,
    /// The teleport icon while a drag is over a drop target.
    pub teleport_symbol_active: String,
}

/// The sections' words.
pub fn detail_copy() -> DetailCopy {
    DetailCopy {
        stream_loading: "Looking for this Space\u{2019}s windows\u{2026}".into(),
        stream_empty: "No open windows in this Space yet.".into(),
        stream_failed: "Can\u{2019}t see this Space\u{2019}s windows yet.".into(),
        stream_no_match: "No windows match your filter.".into(),
        agents_loading: "Looking for this Space\u{2019}s agents\u{2026}".into(),
        agents_empty: "No agents have been started in this Space.".into(),
        agents_failed: "Could not read this Space\u{2019}s agents.".into(),
        agents_no_match: "No agents match your filter.".into(),
        drop_caption: "Drop a file or window".into(),
        send_file: "Send file\u{2026}".into(),
        teleport_app: "Teleport an app\u{2026}".into(),
        teleport_symbol: TELEPORT_SYMBOL.into(),
        teleport_symbol_active: TELEPORT_SYMBOL_ACTIVE.into(),
    }
}

/// What Delete asks first. A Space in your cloud offers both: Delete
/// Permanently (what Cua created there is deleted, through the records of
/// the device that created it) and Remove from List (it keeps running).
fn delete_confirm(space: &Space, remove_only: bool, delete_label: &str) -> DeleteConfirm {
    let name = &space.name;
    if in_your_cloud(space) && !remove_only {
        let place = space
            .cloud_place
            .as_deref()
            .or(space.cloud.as_deref())
            .unwrap_or_default();
        let elsewhere = space.cloud_delete.as_deref() == Some("elsewhere");
        // Created elsewhere: only Remove from List works (the disabled reason says why).
        // Yours: the deletion's reach stays said, since it can't be undone.
        let message = if elsewhere {
            format!("Remove from List keeps it running in {place}.")
        } else {
            format!(
                "Delete Permanently deletes everything Cua created for it in {place}. Remove from List keeps it running."
            )
        };
        return DeleteConfirm {
            title: format!("Delete {name}?"),
            message,
            confirm_label: "Delete Permanently".into(),
            confirm_enabled: !elsewhere,
            disabled_reason: elsewhere.then(|| {
                "Created on another machine: delete it there, or remove it from this list.".into()
            }),
            remove_label: Some("Remove from List".into()),
            cancel_label: "Cancel".into(),
        };
    }
    DeleteConfirm {
        title: format!("{} {name}?", if remove_only { "Remove" } else { "Delete" },),
        message: if remove_only {
            "It is only removed from the list."
        } else {
            "Everything inside it, including its files, is deleted and can't be recovered."
        }
        .into(),
        confirm_label: delete_label.into(),
        confirm_enabled: true,
        disabled_reason: None,
        remove_label: None,
        cancel_label: "Keep".into(),
    }
}

/// The banner when Delete fails.
pub fn delete_failed_text(name: &str, error: &str) -> String {
    format!(
        "Could not delete {name}: {}",
        crate::errors::plain_error(error)
    )
}

/// Processor, memory and storage use of a Space (the SDK's `Space.usage`),
/// for its Memory and Storage facts and its resource panel
/// ([`crate::resources`]). A size shows only when it is the guest's own
/// limit (`*_limited`: a VM, a container's cgroup memory limit).
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpaceUsage {
    /// Cores the guest sees (0 from a guest that does not report it).
    #[serde(default)]
    pub cpu_count: u32,
    /// Busy now, 0 to 100.
    #[serde(default)]
    pub cpu_percent: f64,
    /// 1-minute load average.
    #[serde(default)]
    pub load_average_1m: f64,
    /// Memory in use, bytes.
    pub memory_used: u64,
    /// Memory size, bytes.
    pub memory_total: u64,
    /// `memory_total` is the guest's limit.
    pub memory_limited: bool,
    /// Storage in use, bytes.
    pub disk_used: u64,
    /// Storage size, bytes.
    pub disk_total: u64,
    /// `disk_total` is the guest's own disk.
    pub disk_limited: bool,
}

/// How often a shell refreshes [`SpaceUsage`] while a detail is visible.
pub const USAGE_REFRESH_MS: u64 = 10_000;

/// A size in binary units, labelled the way macOS labels memory: "512 MB",
/// "2.1 GB", "4 GB".
pub fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["MB", "GB", "TB", "PB"];
    let mut v = bytes as f64 / (1024.0 * 1024.0);
    if v < 1.0 {
        return format!("{} KB", (bytes as f64 / 1024.0).round() as u64);
    }
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    let text = if v >= 100.0 {
        format!("{}", v.round() as u64)
    } else {
        let t = crate::to_fixed(v, 1);
        t.strip_suffix(".0").map(str::to_string).unwrap_or(t)
    };
    format!("{text} {}", UNITS[i])
}

/// "2.1 GB / 4 GB".
pub fn usage_text(used: u64, total: u64) -> String {
    format!("{} / {}", format_size(used.min(total)), format_size(total))
}

/// The OS in words: the full string the Space reported ("Ubuntu 24.04.3
/// LTS"), else its product name, else the family ("Linux").
pub fn system_text(space: &Space) -> String {
    if space.os == crate::model::SpaceOs::Unknown {
        return space.os.label().into();
    }
    [&space.os_pretty_name, &space.os_name]
        .into_iter()
        .flatten()
        .map(|s| s.trim())
        .find(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| space.os.label().into())
}

fn fact(label: &str, value: String) -> Fact {
    Fact {
        label: label.into(),
        value,
        copy: None,
        help: None,
        warning: None,
    }
}

/// The Architecture fact: "ARM" or "x64", with a warning when a local
/// Space runs another architecture than this Mac's (`host_arch`): it is
/// emulated, and slow.
pub fn arch_fact(space: &Space, host_arch: Option<&str>) -> Option<Fact> {
    let arch = space.arch.as_deref().and_then(normalize_arch)?;
    let local = space.provider == Some(SpaceProvider::Local);
    Some(Fact {
        warning: emulation_warning(local, host_arch, Some(arch)).map(|help| FactWarning {
            symbol: WARNING_SYMBOL.into(),
            help,
        }),
        ..fact("Architecture", arch_label(arch).unwrap_or(arch).into())
    })
}

/// Status, Image, Identifier, System (the full OS string), Kind,
/// Architecture, Memory, Storage: each only when known.
fn detail_facts(
    space: &Space,
    status: String,
    usage: Option<&SpaceUsage>,
    host_arch: Option<&str>,
) -> Vec<Fact> {
    let hint = space
        .power
        .as_ref()
        .filter(|p| p.off && p.turning_on.is_none() && space.status == SpaceStatus::Suspended)
        .filter(|_| !space.progress.as_ref().is_some_and(|p| p.error.is_some()))
        .map(|p| super::off_hint(p.control).to_string());
    // Unreachable: why, in the shell's words, as the Status row's help.
    let why = space
        .sdk
        .as_ref()
        .filter(|sdk| !sdk.reachable && status == UNREACHABLE)
        .and_then(|sdk| sdk.error.as_deref())
        .filter(|e| !e.trim().is_empty())
        .map(crate::errors::plain_error);
    let mut facts = vec![Fact {
        help: hint.or(why),
        ..fact("Status", status)
    }];
    if let Some(place) = space
        .cloud_place
        .as_deref()
        .filter(|_| in_your_cloud(space))
    {
        facts.push(fact("Location", place.to_string()));
    }
    if let Some(image) = space.image.as_deref().filter(|i| !i.is_empty()) {
        facts.push(Fact {
            help: Some(
                match space.image_digest.as_deref().filter(|d| !d.is_empty()) {
                    Some(digest) => format!("{image}\n{digest}"),
                    None => image.to_string(),
                },
            ),
            copy: Some(fact_copy(image)),
            ..fact("Image", image.to_string())
        });
    }
    // Directly below the Image. A Space being created has no identifier yet.
    if space.progress.is_none() {
        facts.push(Fact {
            copy: Some(fact_copy(&space.id)),
            ..fact("Identifier", space.id.clone())
        });
    }
    let system = system_text(space);
    facts.push(Fact {
        help: Some(system.clone()),
        ..fact("System", system)
    });
    if let Some(kind) = space.kind {
        facts.push(fact("Kind", kind.label().into()));
    }
    facts.extend(arch_fact(space, host_arch));
    if let Some(u) = usage {
        if u.memory_limited && u.memory_total > 0 {
            facts.push(fact("Memory", usage_text(u.memory_used, u.memory_total)));
        }
        // Never a sentinel ("unlimited" as 2^63): only a real size.
        if u.disk_limited && crate::resources::known_size(u.disk_total).is_some() {
            facts.push(fact("Storage", usage_text(u.disk_used, u.disk_total)));
        }
    }
    facts
}

/// The detail of `space`.
pub fn detail(space: &Space) -> SpaceDetail {
    detail_live(space, None, None)
}

/// The Status of a Space the app cannot reach (why is the row's help).
const UNREACHABLE: &str = "Unreachable";

/// The detail of `space` with its current memory and storage use.
/// `host_arch` is this machine's CPU architecture (`arm64`, `x86_64`, ...):
/// a local Space of another one shows a warning on its Architecture.
pub fn detail_live(
    space: &Space,
    usage: Option<&SpaceUsage>,
    host_arch: Option<&str>,
) -> SpaceDetail {
    let reachable = space.sdk.as_ref().is_some_and(|s| s.reachable);
    let is_host = space.id == THIS_MACHINE_ID;
    let creating = space.progress.as_ref();
    let failed = creating.and_then(|p| p.error.clone());
    let deleting = space.status == SpaceStatus::Deleting;
    // Off, or turning on or off: the power word, not the probe's error.
    let powered = space.power.as_ref().is_some_and(|p| {
        p.turning_on.is_some() || (p.off && space.status == SpaceStatus::Suspended)
    });
    let status = match (&space.sdk, creating) {
        _ if deleting || powered => status_text(space),
        (_, Some(p)) => match &p.error {
            Some(_) => "Failed".to_string(),
            // Downloading with a byte count: the bytes line under the bar
            // says how far ("15.2 of 22.2 GB"); an overall percentage here
            // (the whole create's, 58%) would disagree with it (68%).
            None if p.transfer.is_some() => p.label.clone(),
            None => format!("{} {}", p.label, percent(p.permille)),
        },
        // The probe's error is its help (the row's tooltip), not the value.
        (Some(sdk), None) if !sdk.reachable => UNREACHABLE.into(),
        _ => status_text(space),
    };
    let preview_text = match (creating, &failed) {
        // This machine's own screen is never streamed here: a stream of
        // the screen you are looking at only mirrors itself. Its page says
        // so instead of waiting for a desktop that never comes.
        _ if is_host => host_desktop_note(space.os),
        _ if deleting => status_text(space),
        (_, Some(e)) => e.clone(),
        (Some(p), None) => p.label.clone(),
        (None, None) if space.status == SpaceStatus::Provisioning => "Starting\u{2026}".into(),
        // Turning on or off, or off: said so, not "Not reachable".
        (None, None) if powered => status_text(space),
        (None, None) if reachable => "Loading the desktop\u{2026}".into(),
        (None, None) => "Not reachable".into(),
    };
    let remove_only = added_by_address(space) || super::creating::is_pending(&space.id);
    let can_stream = !is_host
        && creating.is_none()
        && space.sdk.as_ref().is_none_or(|s| s.reachable)
        && space.status != SpaceStatus::Provisioning
        && !deleting;
    let delete_label = if remove_only {
        "Remove"
    } else {
        "Delete Space"
    };
    let mut actions = Vec::new();
    if !is_host {
        let action = |id, label: &str, symbol: Option<&str>, help: &str, enabled| DetailAction {
            id,
            label: label.into(),
            symbol: symbol.map(str::to_string),
            help: help.into(),
            enabled,
            destructive: id == DetailActionId::Delete,
            primary: id == DetailActionId::Open,
            busy: false,
        };
        actions.push(action(
            DetailActionId::Teleport,
            "Teleport an app",
            Some(TELEPORT_SYMBOL),
            "Teleport an app into this Space",
            can_stream,
        ));
        actions.push(action(
            DetailActionId::Pip,
            "Picture in picture",
            Some("pip.enter"),
            "Picture in picture",
            can_stream,
        ));
        actions.push(action(
            DetailActionId::Share,
            "Share",
            Some("person.badge.plus"),
            "Share this Space",
            can_stream,
        ));
        // One still being created can be cancelled (it stops, and what it
        // made is removed).
        if let Some(p) = creating.filter(|p| p.error.is_none()) {
            actions.push(DetailAction {
                id: DetailActionId::Cancel,
                // The same width either way (the row and the preview say
                // Cancelling).
                label: "Cancel".into(),
                symbol: None,
                help: "Stop creating this Space and remove what it made".into(),
                enabled: p.cancellable,
                destructive: false,
                primary: false,
                busy: false,
            });
        }
        // The power button, next to Delete.
        if let Some(b) = power_button(space) {
            actions.push(DetailAction {
                id: DetailActionId::Power,
                label: english(&b.help),
                symbol: Some(b.symbol),
                help: english(&b.help),
                enabled: b.enabled,
                destructive: false,
                primary: false,
                busy: b.busy,
            });
        }
        // A failed create is removed from the list; one still starting has
        // nothing to delete yet; one being deleted is already going.
        if space.sdk.is_some() || failed.is_some() {
            actions.push(action(
                DetailActionId::Delete,
                delete_label,
                Some("trash"),
                if deleting {
                    "Deleting this Space\u{2026}"
                } else if remove_only {
                    "Remove from the list"
                } else if in_your_cloud(space) && creating.is_none() {
                    "Delete this Space or remove it from the list"
                } else {
                    "Delete this Space"
                },
                !deleting,
            ));
        }
        actions.push(action(
            DetailActionId::Open,
            "Open",
            None,
            "Open the desktop in its own window",
            can_stream,
        ));
    }
    // This machine is not a Space: no windows or agents to ask it for.
    let show_sections = !is_host && space.sdk.is_some() && reachable && !deleting;
    SpaceDetail {
        id: space.id.clone(),
        title: space.name.clone(),
        facts: detail_facts(space, status, usage, host_arch),
        is_host,
        show_sections,
        can_stream,
        preview_text,
        progress: creating.filter(|p| p.error.is_none()).map(|p| p.permille),
        progress_text: creating
            .filter(|p| p.error.is_none())
            .and_then(|p| p.transfer.clone()),
        delete_label: delete_label.into(),
        remove_only,
        power_error: power_error(space),
        access: None,
        desktop_note: is_host.then(|| host_desktop_note(space.os)),
        new_space: None,
        actions,
        confirm: delete_confirm(space, remove_only, delete_label),
        sections: if show_sections {
            ["Stream", "Agents", "Teleport"]
                .iter()
                .map(|s| s.to_string())
                .collect()
        } else {
            vec![]
        },
    }
}

/// [`detail_live`] as this device sees it. `access` is why this device
/// cannot open the account's machines (signed in, not enrolled;
/// [`crate::devices::machine_access_notice`]): every Space reached through
/// the relay then shows its Connect greyed out under that line, says why
/// in its Status, and nothing that needs a connection is offered. One of
/// your machines that does not share its desktop shows [`desktop_note`] in
/// place of its desktop, Stream, Agents and Teleport, and New Space on it
/// when it provides Spaces.
pub fn detail_for(
    space: &Space,
    usage: Option<&SpaceUsage>,
    host_arch: Option<&str>,
    access: Option<&crate::devices::MachineAccessNotice>,
) -> SpaceDetail {
    let mut d = detail_live(space, usage, host_arch);
    let connection = [
        DetailActionId::Teleport,
        DetailActionId::Pip,
        DetailActionId::Share,
        DetailActionId::Open,
    ];
    if let Some(access) = access.filter(|_| space.id.starts_with("relay:")) {
        d.can_stream = false;
        d.show_sections = false;
        d.sections.clear();
        d.preview_text = access.text.clone();
        if let Some(status) = d.facts.iter_mut().find(|f| f.label == "Status") {
            status.value = access.status.clone();
        }
        for a in d.actions.iter_mut().filter(|a| connection.contains(&a.id)) {
            a.enabled = false;
        }
        d.access = Some(access.clone());
        return d;
    }
    if let Some(note) = desktop_note(space) {
        d.can_stream = false;
        d.show_sections = false;
        d.sections.clear();
        d.preview_text = note.clone();
        d.actions.retain(|a| {
            !matches!(
                a.id,
                DetailActionId::Teleport | DetailActionId::Pip | DetailActionId::Open
            )
        });
        let host_id = crate::machines::direct_host_id(space)
            .unwrap_or_else(|| space.id.trim_start_matches("relay:"));
        d.new_space = super::has_feature(space, HOST_SPACES_FEATURE).then(|| NewSpaceOn {
            label: format!("New Space on {}\u{2026}", space.name),
            on: format!("host:{host_id}"),
        });
        d.desktop_note = Some(note);
    }
    d
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::SpaceRow;

    /// Only This machine is not a Space to open: an empty id selects nothing,
    /// choosing it does, and a real Space wins over it.
    #[test]
    fn matches_name_detail_or_id_ignoring_case_and_spaces() {
        let f = ["Design Review", "Agent testing", "relay:mini/space-1"];
        assert!(matches("", &f));
        assert!(matches("   ", &f));
        assert!(matches("  design ", &f));
        assert!(matches("TESTING", &f));
        assert!(matches("mini/", &f));
        assert!(!matches("ubuntu", &f));
        assert!(!matches("x", &[]));
    }

    #[test]
    fn this_machine_alone_selects_nothing() {
        use crate::host::this_machine_space;
        use crate::model::SpaceOs;
        let machine = this_machine_space(None, 0, SpaceOs::Macos);
        assert!(effective_selection(std::slice::from_ref(&machine), "").is_none());
        assert_eq!(
            effective_selection(std::slice::from_ref(&machine), "this-mac").map(|s| s.id.as_str()),
            Some("this-mac")
        );
        let real = super::super::row_to_space(&local_row("local:box", None, None, None), 0);
        let both = [machine, real];
        assert_eq!(
            effective_selection(&both, "").map(|s| s.id.as_str()),
            Some("local:box")
        );
        assert_eq!(
            effective_selection(&both, "this-mac").map(|s| s.id.as_str()),
            Some("this-mac")
        );
    }

    /// This machine's own desktop, opened as a Space page (the Computers
    /// page's "This computer · Desktop" row) while the host shares it: the
    /// shell's roster marks it reachable, yet nothing ever streams it here.
    /// Its page says why instead of "Loading the desktop…" forever, and
    /// asks it for no windows or agents ("window host is not up", "Could
    /// not read this Space's agents").
    #[test]
    fn this_machines_desktop_says_why_instead_of_loading_forever() {
        use crate::host::{HostSummaryInput, this_machine_space};
        use crate::model::{SpaceOs, SpaceSdkRef};
        let sharing = HostSummaryInput {
            configured: true,
            service_running: true,
            sharing: true,
            online: Some(true),
            mode: Some("relay".into()),
            ..Default::default()
        };
        for os in [SpaceOs::Macos, SpaceOs::Windows, SpaceOs::Linux] {
            let mut host = this_machine_space(Some(&sharing), 0, os);
            host.sdk = Some(SpaceSdkRef {
                features: vec![],
                spacesd_version: String::new(),
                reachable: true,
                error: None,
            });
            for d in [detail(&host), detail_for(&host, None, None, None)] {
                assert!(d.is_host);
                assert!(!d.can_stream);
                assert!(!d.show_sections, "no Stream or Agents for {os:?}");
                assert!(d.sections.is_empty());
                assert_eq!(d.preview_text, host_desktop_note(os));
                assert_eq!(d.desktop_note.as_deref(), Some(d.preview_text.as_str()));
                assert!(d.preview_text.contains(os.this_machine_lower()));
            }
        }
    }

    /// Drift guard: "Loading the desktop…" is a wait for a stream, so it
    /// only ever shows where a stream can open. A page that cannot stream
    /// says why (or what it waits for) in its own words.
    #[test]
    fn loading_the_desktop_only_shows_where_a_stream_can_open() {
        use crate::host::{HostSummaryInput, this_machine_space};
        use crate::model::{SpaceOs, SpaceSdkRef, SpaceStatus};
        let sdk = |reachable| SpaceSdkRef {
            features: vec![],
            spacesd_version: String::new(),
            reachable,
            error: None,
        };
        let mut spaces = vec![];
        for status in [None, Some(HostSummaryInput::default())] {
            let mut host = this_machine_space(status.as_ref(), 0, SpaceOs::Macos);
            spaces.push(host.clone());
            host.sdk = Some(sdk(true));
            spaces.push(host);
        }
        let base = super::super::row_to_space(&local_row("local:a", None, None, None), 0);
        for st in [
            SpaceStatus::Running,
            SpaceStatus::Local,
            SpaceStatus::Suspended,
            SpaceStatus::Provisioning,
            SpaceStatus::Deleting,
        ] {
            for reachable in [true, false] {
                let mut s = base.clone();
                s.status = st;
                s.sdk = Some(sdk(reachable));
                spaces.push(s);
            }
        }
        for s in &spaces {
            let d = detail(s);
            if !d.can_stream {
                assert_ne!(
                    d.preview_text, "Loading the desktop\u{2026}",
                    "{} ({:?}) cannot stream but says it is loading",
                    s.id, s.status
                );
            }
        }
    }

    fn local_row(
        id: &str,
        image: Option<&str>,
        kind: Option<&str>,
        arch: Option<&str>,
    ) -> SpaceRow {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "name": "box",
            "provider": id.split(':').next().unwrap(),
            "os": "linux",
            "reachable": true,
            "image": image,
            "kind": kind,
            "arch": arch,
        }))
        .unwrap()
    }

    fn fact_of<'a>(d: &'a SpaceDetail, label: &str) -> Option<&'a Fact> {
        d.facts.iter().find(|f| f.label == label)
    }

    /// A Space the app cannot reach says "Unreachable"; the probe's error
    /// is the row's help (in plain words), never the Status itself.
    #[test]
    fn an_unreachable_space_says_unreachable_with_why_as_help() {
        for (raw, why) in [
            (
                "cua-spacesd is not available: relay:studio has no cua-spacesd (gRPC: relay assertion refused)",
                "cua-spacesd is not available: relay:studio has no cua-spacesd (gRPC: relay assertion refused)",
            ),
            (
                "transport: Connection refused (os error 61)",
                crate::errors::DAEMON_NOT_RUNNING,
            ),
        ] {
            let mut space = machine(&[], false);
            space.sdk.as_mut().unwrap().error = Some(raw.into());
            let d = detail_live(&space, None, None);
            let status = fact_of(&d, "Status").unwrap();
            assert_eq!(status.value, "Unreachable");
            assert_eq!(status.help.as_deref(), Some(why));
        }
        // No error: no help.
        let d = detail_live(&machine(&[], false), None, None);
        assert_eq!(fact_of(&d, "Status").unwrap().value, "Unreachable");
        assert_eq!(fact_of(&d, "Status").unwrap().help, None);
    }

    /// One of your machines on the relay, as the app's probe saw it.
    fn machine(features: &[&str], reachable: bool) -> Space {
        let row: SpaceRow = serde_json::from_value(serde_json::json!({
            "id": "relay:m1",
            "name": "Studio",
            "provider": "relay",
            "os": "macos",
            "reachable": reachable,
            "features": features,
        }))
        .unwrap();
        super::super::row_to_space(&row, 0)
    }

    fn ids(d: &SpaceDetail) -> Vec<DetailActionId> {
        d.actions.iter().map(|a| a.id).collect()
    }

    const SHARED: &[&str] = &["desktop_stream", "window_stream", "host_spaces"];

    /// Enrolled: nothing changes. Not enrolled, waiting or expired: the
    /// machine is listed, Connect is greyed out under the notice, Status
    /// says why and nothing that needs a connection is offered.
    #[test]
    fn a_machine_seen_from_a_device_that_is_not_enrolled() {
        use crate::devices::{EnrollmentKind, machine_access_notice};
        let m = machine(SHARED, true);
        let enrolled = detail_for(&m, None, None, None);
        assert_eq!(enrolled, detail_live(&m, None, None));
        assert!(enrolled.can_stream && enrolled.access.is_none());
        for (kind, status) in [
            (EnrollmentKind::NeedsEnrollment, "Not trusted yet"),
            (EnrollmentKind::Waiting, "Waiting to be added"),
            (EnrollmentKind::Due, "Needs a quick check"),
        ] {
            let notice = machine_access_notice(kind, Some("K7QX-M2RP")).unwrap();
            // Unreachable (the relay refuses it): still listed, still explained.
            for reachable in [false, true] {
                let d = detail_for(&machine(&[], reachable), None, None, Some(&notice));
                assert_eq!(d.access.as_ref(), Some(&notice));
                assert!(!d.can_stream && !d.show_sections && d.sections.is_empty());
                assert_eq!(fact_of(&d, "Status").unwrap().value, status);
                assert!(
                    d.actions
                        .iter()
                        .filter(|a| matches!(
                            a.id,
                            DetailActionId::Open | DetailActionId::Teleport | DetailActionId::Pip
                        ))
                        .all(|a| !a.enabled)
                );
                assert!(d.desktop_note.is_none());
            }
        }
        // A Space that is not reached through the relay is not affected.
        let local = super::super::row_to_space(&local_row("local:a", None, None, None), 0);
        let notice = machine_access_notice(EnrollmentKind::NeedsEnrollment, None).unwrap();
        assert!(
            detail_for(&local, None, None, Some(&notice))
                .access
                .is_none()
        );
    }

    /// Desktop shared: Stream, Agents and Teleport as before. Not shared
    /// (Spaces still provided): the note, no desktop actions, New Space on
    /// it. Neither: the note alone. A machine that has not answered, or an
    /// older one that does not say, counts as sharing.
    #[test]
    fn a_machine_that_does_not_share_its_desktop() {
        let shared = detail_for(&machine(SHARED, true), None, None, None);
        assert_eq!(shared.sections, ["Stream", "Agents", "Teleport"]);
        assert!(shared.desktop_note.is_none() && shared.new_space.is_none());
        assert_eq!(shares_desktop(&machine(SHARED, true)), Some(true));

        let spaces_only = machine(&["host_spaces", "files"], true);
        assert_eq!(shares_desktop(&spaces_only), Some(false));
        let d = detail_for(&spaces_only, None, None, None);
        assert_eq!(
            d.desktop_note.as_deref(),
            Some("Studio isn\u{2019}t sharing its desktop. You can still create Spaces on it.")
        );
        assert!(!d.can_stream && !d.show_sections && d.sections.is_empty());
        assert!(ids(&d).iter().all(|a| !matches!(
            a,
            DetailActionId::Teleport | DetailActionId::Pip | DetailActionId::Open
        )));
        assert_eq!(
            d.new_space,
            Some(NewSpaceOn {
                label: "New Space on Studio\u{2026}".into(),
                on: "host:m1".into()
            })
        );

        let neither = detail_for(&machine(&["files"], true), None, None, None);
        assert_eq!(
            neither.desktop_note.as_deref(),
            Some("Studio isn\u{2019}t sharing its desktop or Spaces.")
        );
        assert!(neither.new_space.is_none() && neither.sections.is_empty());

        // Unknown: offline, or no features reported.
        assert_eq!(shares_desktop(&machine(&["host_spaces"], false)), None);
        assert_eq!(shares_desktop(&machine(&[], true)), None);
        assert!(
            detail_for(&machine(&[], true), None, None, None)
                .desktop_note
                .is_none()
        );
        // Only your machines: a Space added by address without a desktop is
        // not "not sharing".
        let direct =
            super::super::row_to_space(&local_row("direct:10.0.0.5:3211", None, None, None), 0);
        assert_eq!(shares_desktop(&direct), None);
    }

    /// The user's Macs after updating to 0.7.0: a spare Mac
    /// (`relay:9e9d…`, "Mac.localdomain") shares, keeps its desktop
    /// private, provides Spaces with none running and runs the cua-spacesd
    /// of an older app (0.2.2); this Mac (`relay:b695…`) is not sharing.
    const OTHER_MAC: &str = "9e9d969d41649428f693b403f6f8f225";
    const THIS_MAC: &str = "b6953d14ff94b10fcbb38bdd13c47824";

    fn roster_row(
        id: &str,
        name: &str,
        version: &str,
        features: &[&str],
        reachable: bool,
        error: Option<&str>,
    ) -> Space {
        let row: SpaceRow = serde_json::from_value(serde_json::json!({
            "id": id,
            "name": name,
            "provider": id.split(':').next().unwrap(),
            "spacesdVersion": version,
            "features": features,
            "os": "macos",
            "reachable": reachable,
            "error": error,
        }))
        .unwrap();
        super::super::row_to_space(&row, 0)
    }

    /// One of your machines that is online and provides Spaces is listed
    /// under "My machines" whatever it shares and whichever cua-spacesd it
    /// runs: desktop off with Spaces on and none running (a current host
    /// says so in its features), an older host that reports every feature
    /// or whose probe was refused or has not answered yet.
    #[test]
    fn your_other_machine_is_listed_whatever_it_shares_or_runs() {
        let other = format!("relay:{OTHER_MAC}");
        let this = format!("relay:{THIS_MAC}");
        let probes: [(&[&str], bool, Option<&str>); 4] = [
            // Current cua-spacesd, desktop not shared: desktop features
            // unsupported, host_spaces on.
            (&["pty", "files", "host_spaces"], true, None),
            // 0.2.2 reports the desktop's features to anyone.
            (
                &["pty", "desktop_stream", "window_stream", "host_spaces"],
                true,
                None,
            ),
            // Refused or unanswered: no features at all.
            (&[], false, Some("permission denied: desktop not shared")),
            (&[], false, None),
        ];
        for (features, reachable, error) in probes {
            let spaces = vec![
                roster_row(
                    "local:space-753034eaaf",
                    "Apple-Virtual-Machine-1.local",
                    "0.1.1",
                    &["pty"],
                    true,
                    None,
                ),
                roster_row(
                    &other,
                    "Mac.localdomain",
                    "0.2.2",
                    features,
                    reachable,
                    error,
                ),
                roster_row(
                    &this,
                    "Dillons-MacBook-Pro-2.local",
                    "0.2.0",
                    &[],
                    false,
                    None,
                ),
            ];
            let listed = without_this_relay_machine(&spaces, Some(THIS_MAC));
            let view = sidebar(&listed, "", "");
            let mine = view
                .sections
                .iter()
                .find(|s| s.title.code == "spaces.sidebar.section.my_computers")
                .unwrap_or_else(|| panic!("no My machines for {features:?} {error:?}: {view:?}"));
            assert_eq!(
                mine.rows.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
                [other.as_str()],
                "{features:?} {error:?}"
            );
            assert!(
                view.sections
                    .iter()
                    .any(|s| s.title.code == "spaces.sidebar.section.this_mac"
                        && s.rows.iter().any(|r| r.id == "local:space-753034eaaf"))
            );
        }
        // Desktop not shared but providing Spaces: its detail says so, with
        // Spaces still offered (not hidden as "shares nothing").
        let m = roster_row(
            &other,
            "Mac.localdomain",
            "0.2.2",
            &["pty", "host_spaces"],
            true,
            None,
        );
        assert_eq!(shares_desktop(&m), Some(false));
        assert_eq!(
            desktop_note(&m).as_deref(),
            Some(
                "Mac.localdomain isn\u{2019}t sharing its desktop. You can still create Spaces on it."
            )
        );
    }

    /// This Mac is left out by its exact relay machine id only: never by
    /// a prefix, another case, or the other Mac's id.
    #[test]
    fn this_mac_is_excluded_only_by_its_exact_id() {
        let spaces: Vec<Space> = [
            format!("relay:{OTHER_MAC}"),
            format!("relay:{THIS_MAC}"),
            format!("relay:{THIS_MAC}0"),
            "relay:b6953d14".to_string(),
            format!("relay:{}", THIS_MAC.to_uppercase()),
        ]
        .iter()
        .map(|id| roster_row(id, "Mac", "0.2.2", &[], true, None))
        .collect();
        let ids = |v: Vec<Space>| v.into_iter().map(|s| s.id).collect::<Vec<_>>();
        let all = ids(spaces.clone());
        let without = |own: &str| ids(without_this_relay_machine(&spaces, Some(own)));
        let mut want = all.clone();
        want.retain(|id| *id != format!("relay:{THIS_MAC}"));
        assert_eq!(without(THIS_MAC), want);
        // A prefix or a near miss of this Mac's id drops nothing else.
        assert_eq!(without("b6953d14ff94"), all);
        assert_eq!(without(&format!("relay:{THIS_MAC}")), all);
        assert_eq!(without(&format!(" {THIS_MAC}")), all);
        // Not set up as a host: nothing is dropped.
        assert_eq!(ids(without_this_relay_machine(&spaces, None)), all);
    }

    /// This machine's own relay entry is dropped by id; another machine
    /// of the same name and the Spaces this machine provides stay.
    #[test]
    fn this_machine_is_not_one_of_your_machines() {
        let mut own = machine(SHARED, true);
        own.id = "relay:aaaa01".into();
        own.name = "Dana's MacBook Pro".into();
        let mut twin = own.clone();
        twin.id = "relay:bbbb02".into();
        let mut provided = machine(SHARED, true);
        provided.id = "relay:s1".into();
        provided.host = Some("aaaa01".into());
        let spaces = vec![own, twin, provided];
        let ids = |v: Vec<Space>| v.into_iter().map(|s| s.id).collect::<Vec<_>>();
        assert_eq!(
            ids(without_this_relay_machine(&spaces, Some("aaaa01"))),
            ["relay:bbbb02", "relay:s1"]
        );
        assert_eq!(ids(without_this_relay_machine(&spaces, None)).len(), 3);
        assert_eq!(ids(without_this_relay_machine(&spaces, Some(""))).len(), 3);
    }

    /// The Spaces a machine provides, for its detail.
    #[test]
    fn hosted_rows_are_the_spaces_a_machine_provides() {
        let mut child = machine(SHARED, true);
        child.id = "relay:s1".into();
        child.name = "Linux".into();
        child.host = Some("m1".into());
        let mut other = child.clone();
        other.id = "relay:s2".into();
        other.host = Some("m9".into());
        let spaces = vec![machine(SHARED, true), child, other];
        let rows = hosted_rows(&spaces, "relay:m1", "");
        assert_eq!(
            rows.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            ["relay:s1"]
        );
        assert!(hosted_rows(&spaces, "local:a", "").is_empty());
    }

    #[test]
    fn direct_host_matches_both_space_id_and_name_keyed_children_in_sidebar_and_hosted_rows() {
        let direct_host = Space {
            id: "direct:10.0.0.5:3211".into(),
            name: "lab-box".into(),
            provider: Some(SpaceProvider::Direct),
            host: None,
            sdk: Some(crate::model::SpaceSdkRef {
                features: vec![HOST_SPACES_FEATURE.into()],
                spacesd_version: "0.17.2".into(),
                reachable: true,
                error: None,
            }),
            ..machine(SHARED, true)
        };
        let by_id_child = Space {
            id: "direct:10.0.0.5:41000".into(),
            name: "id-kid".into(),
            provider: Some(SpaceProvider::Direct),
            host: Some("direct:10.0.0.5:3211".into()),
            ..machine(SHARED, true)
        };
        let by_name_child = Space {
            id: "pending:1".into(),
            name: "name-kid".into(),
            provider: Some(SpaceProvider::Direct),
            host: Some("lab-box".into()),
            ..machine(SHARED, true)
        };
        let colliding_relay_child = Space {
            id: "relay:lab-box/space-1".into(),
            name: "relay-kid".into(),
            provider: Some(SpaceProvider::Relay),
            host: Some("lab-box".into()),
            ..machine(SHARED, true)
        };
        let spaces = vec![
            direct_host,
            by_id_child,
            by_name_child,
            colliding_relay_child,
        ];

        let hosted: Vec<String> = hosted_rows(&spaces, "direct:10.0.0.5:3211", "")
            .into_iter()
            .map(|r| r.id)
            .collect();
        assert_eq!(hosted, ["direct:10.0.0.5:41000", "pending:1"]);

        let view = sidebar(&spaces, "", "");
        let connected = view
            .sections
            .iter()
            .find(|s| s.title.code == SECTION_ORDER[1])
            .expect("Connected section");
        let rows: Vec<(&str, bool)> = connected
            .rows
            .iter()
            .map(|r| (r.id.as_str(), r.nested))
            .collect();
        assert_eq!(
            rows,
            [
                ("direct:10.0.0.5:3211", false),
                ("direct:10.0.0.5:41000", true),
                ("pending:1", true),
            ]
        );
    }

    #[test]
    fn a_storage_fact_never_shows_a_sentinel() {
        let space = super::super::row_to_space(
            &local_row("local:o", Some("ghcr.io/trycua/linux:24.04"), None, None),
            0,
        );
        for total in [i64::MAX as u64, u64::MAX, 0] {
            let usage = SpaceUsage {
                disk_used: 1 << 20,
                disk_total: total,
                disk_limited: true,
                ..Default::default()
            };
            let d = detail_live(&space, Some(&usage), None);
            assert_eq!(fact_of(&d, "Storage"), None, "{total}");
        }
        let real = SpaceUsage {
            disk_used: 2 << 30,
            disk_total: 4 << 30,
            disk_limited: true,
            ..Default::default()
        };
        assert_eq!(
            fact_of(&detail_live(&space, Some(&real), None), "Storage")
                .unwrap()
                .value,
            "2 GB / 4 GB"
        );
    }

    #[test]
    fn kind_and_architecture_facts_warn_about_emulation_on_this_mac_only() {
        let omarchy = super::super::row_to_space(
            &local_row("local:o", Some("ghcr.io/trycua/omarchy:edge"), None, None),
            0,
        );
        // Before the Space reports anything: the catalog's distribution,
        // kind and (single) platform.
        assert_eq!(system_text(&omarchy), "Omarchy");
        let d = detail_live(&omarchy, None, Some("aarch64"));
        assert_eq!(fact_of(&d, "Kind").unwrap().value, "Virtual machine");
        let arch = fact_of(&d, "Architecture").unwrap();
        assert_eq!(arch.value, "x64");
        let w = arch.warning.as_ref().expect("emulated on this Mac");
        assert_eq!(w.symbol, "exclamationmark.triangle");
        assert_eq!(
            w.help,
            "Emulated on this Mac\u{2019}s ARM processor. Performance may be degraded."
        );
        let labels: Vec<&str> = d.facts.iter().map(|f| f.label.as_str()).collect();
        assert_eq!(
            labels,
            [
                "Status",
                "Image",
                "Identifier",
                "System",
                "Kind",
                "Architecture"
            ]
        );
        // The same platform as this Mac: no warning.
        let native = super::super::row_to_space(
            &local_row("local:u", None, Some("container"), Some("aarch64")),
            0,
        );
        let d = detail_live(&native, None, Some("arm64"));
        assert_eq!(fact_of(&d, "Kind").unwrap().value, "Container");
        let arch = fact_of(&d, "Architecture").unwrap();
        assert_eq!((arch.value.as_str(), arch.warning.as_ref()), ("ARM", None));
        assert!(
            fact_of(&detail_live(&omarchy, None, None), "Architecture")
                .unwrap()
                .warning
                .is_none()
        );
        // Unknown kind and arch (a Space added by address): no rows.
        let direct =
            super::super::row_to_space(&local_row("direct:10.0.0.5:3211", None, None, None), 0);
        let d = detail_live(&direct, None, Some("arm64"));
        assert!(fact_of(&d, "Kind").is_none() && fact_of(&d, "Architecture").is_none());
        // What the Space reports wins over the catalog.
        let mut reported = local_row("local:o", Some("ghcr.io/trycua/omarchy:edge"), None, None);
        reported.os_name = Some("Arch Linux".into());
        let s = super::super::row_to_space(&reported, 0);
        assert_eq!(system_text(&s), "Arch Linux");
    }

    #[test]
    fn sizes_read_like_macos() {
        assert_eq!(format_size(512 * 1024 * 1024), "512 MB");
        assert_eq!(format_size(4 << 30), "4 GB");
        assert_eq!(format_size(2_254_857_830), "2.1 GB");
        assert_eq!(format_size(500 << 30), "500 GB");
        assert_eq!(format_size(2 << 40), "2 TB");
        assert_eq!(format_size(1000), "1 KB");
        assert_eq!(usage_text(5 << 30, 4 << 30), "4 GB / 4 GB");
    }

    #[test]
    fn only_the_identifier_has_a_copy_button() {
        let row = SpaceRow {
            hidden: false,
            parent: None,
            job_name: None,
            job_gpu: false,
            job_run: None,
            id: "direct:127.0.0.1:34752".into(),
            name: "studio".into(),
            display_name: None,
            provider: "direct".into(),
            spacesd_version: "0.4.0".into(),
            features: vec![],
            added_at: None,
            os: None,
            os_name: None,
            reachable: true,
            error: None,
            os_pretty_name: None,
            image: None,
            image_digest: None,
            kind: None,
            arch: None,
            host: None,
            host_name: None,
            power: None,
            power_state: None,
            cloud: None,
            cloud_place: None,
            cloud_delete: None,
            stop_reason: None,
            sharing: None,
        };
        let d = detail(&super::super::row_to_space(&row, 0));
        // Added by address: no image row, so only the identifier copies.
        let copies: Vec<(&str, &FactCopy)> = d
            .facts
            .iter()
            .filter_map(|f| f.copy.as_ref().map(|c| (f.label.as_str(), c)))
            .collect();
        assert_eq!(copies.len(), 1);
        let (label, copy) = copies[0];
        assert_eq!(label, "Identifier");
        assert_eq!(copy.text, "direct:127.0.0.1:34752");
    }

    #[test]
    fn a_space_being_deleted_neither_streams_nor_deletes_again() {
        let row = SpaceRow {
            hidden: false,
            parent: None,
            job_name: None,
            job_gpu: false,
            job_run: None,
            id: "local:demo".into(),
            name: "demo".into(),
            display_name: None,
            provider: "local".into(),
            spacesd_version: "0.4.0".into(),
            features: vec!["desktop_stream".into()],
            added_at: None,
            os: None,
            os_name: None,
            reachable: true,
            error: None,
            os_pretty_name: None,
            image: None,
            image_digest: None,
            kind: None,
            arch: None,
            host: None,
            host_name: None,
            power: None,
            power_state: None,
            cloud: None,
            cloud_place: None,
            cloud_delete: None,
            stop_reason: None,
            sharing: None,
        };
        let space = super::super::creating::deleting_space(&super::super::row_to_space(&row, 0));
        let d = detail(&space);
        assert_eq!(d.facts[0].value, "Deleting\u{2026}");
        assert_eq!(d.preview_text, "Deleting\u{2026}");
        assert!(!d.can_stream && !d.show_sections && d.sections.is_empty());
        assert!(d.actions.iter().all(|a| !a.enabled));
        let sb = sidebar(std::slice::from_ref(&space), "", "");
        let r = &sb.sections[0].rows[0];
        assert_eq!(
            (r.status_text.code.as_str(), r.dim),
            ("spaces.status.deleting", true)
        );
        assert_eq!((r.progress, r.trailing.as_deref()), (None, None));
    }

    #[test]
    fn spaces_a_machine_provides_nest_under_it_and_delete_there() {
        let relay = |id: &str, name: &str, host: Option<&str>| {
            crate::spaces::row_to_space(
                &serde_json::from_value(serde_json::json!({
                    "id": id,
                    "name": name,
                    "provider": "relay",
                    "reachable": true,
                    "host": host,
                    "hostName": host.map(|_| "Mac mini (spare)"),
                }))
                .unwrap(),
                0,
            )
        };
        let spaces = vec![
            relay("relay:space-1", "mac-1", Some("hostmachine1")),
            relay("relay:studio0001", "Studio", None),
            relay("relay:hostmachine1", "Mac mini (spare)", None),
            relay("relay:space-2", "linux-1", Some("hostmachine1")),
            relay("relay:space-9", "orphan", Some("gone00001")),
        ];
        let v = sidebar(&spaces, "", "");
        let mine = v
            .sections
            .iter()
            .find(|s| s.title.code == "spaces.sidebar.section.my_computers")
            .unwrap();
        let rows: Vec<(&str, bool)> = mine
            .rows
            .iter()
            .map(|r| (r.id.as_str(), r.nested))
            .collect();
        assert_eq!(
            rows,
            [
                ("relay:studio0001", false),
                ("relay:hostmachine1", false),
                ("relay:space-1", true),
                ("relay:space-2", true),
                ("relay:space-9", false),
            ]
        );
        assert_eq!(spaces[0].detail, "On Mac mini (spare)");
        // Created by cua on that machine: Delete deletes it there.
        assert!(!added_by_address(&spaces[0]));
        assert!(added_by_address(&spaces[1]));
    }

    fn powered(id: &str, power: &str, state: Option<&str>, reachable: bool) -> Space {
        let row: SpaceRow = serde_json::from_value(serde_json::json!({
            "id": id, "name": "box", "provider": id.split(':').next().unwrap(),
            "os": "linux", "reachable": reachable, "power": power, "powerState": state,
        }))
        .unwrap();
        super::super::row_to_space(&row, 0)
    }

    #[test]
    fn a_space_that_stopped_on_its_own_says_why() {
        let row: SpaceRow = serde_json::from_value(serde_json::json!({
            "id": "local:a", "name": "box", "provider": "local", "os": "linux",
            "reachable": false, "power": "stop", "powerState": "stopped",
            "stopReason": "out of memory",
        }))
        .unwrap();
        let s = super::super::row_to_space(&row, 0);
        assert_eq!(status_text(&s), "Stopped: out of memory");
        assert_eq!(s.detail, "Stopped: out of memory");
        // Turned off on purpose: one word, as before.
        let asked = powered("local:a", "stop", Some("stopped"), false);
        assert_eq!(status_text(&asked), "Stopped");
        // A reason never shows on a Space that runs again.
        let running: SpaceRow = serde_json::from_value(serde_json::json!({
            "id": "local:a", "name": "box", "provider": "local", "os": "linux",
            "reachable": true, "power": "stop", "powerState": "running",
            "stopReason": "out of memory",
        }))
        .unwrap();
        let s = super::super::row_to_space(&running, 0);
        assert_eq!(status_text(&s), "Running");
        assert_eq!(s.power.and_then(|p| p.stop_reason), None);
    }

    fn help(s: &Space) -> Option<(String, bool, bool)> {
        power_button(s).map(|b| (english(&b.help), b.turn_on, b.enabled))
    }

    #[test]
    fn the_power_button_says_what_a_press_does() {
        let on = |h: &str, turn_on| Some((h.to_string(), turn_on, true));
        assert_eq!(
            help(&powered("local:a", "suspend", Some("running"), true)),
            on("Suspend", false)
        );
        assert_eq!(
            help(&powered("local:a", "suspend", Some("suspended"), false)),
            on("Resume", true)
        );
        assert_eq!(
            help(&powered("local:a", "stop", Some("running"), true)),
            on("Turn off", false)
        );
        assert_eq!(
            help(&powered("local:a", "stop", Some("stopped"), false)),
            on("Turn on", true)
        );
        // A Space one of your machines provides has no recorded state: off
        // while it does not answer.
        assert_eq!(
            help(&powered("relay:space-1", "stop", None, false)),
            on("Turn on", true)
        );
        // Recorded running but not answering (booting, a broken driver):
        // it is on, so the button turns it off.
        let s = powered("local:a", "suspend", Some("running"), false);
        assert_eq!(help(&s), on("Suspend", false));
        assert_eq!(status_text(&s), "Suspended");
        // Off: the row says how, and the detail does not blame a probe.
        let off = powered("local:a", "stop", Some("stopped"), true);
        assert_eq!(
            (off.status, status_text(&off).as_str()),
            (SpaceStatus::Suspended, "Stopped")
        );
        assert_eq!(off.detail, "Stopped");
        let d = detail(&off);
        assert_eq!(
            (d.facts[0].value.as_str(), d.preview_text.as_str()),
            ("Stopped", "Stopped")
        );
        // One word for off; how it is off is the Status fact's tooltip.
        assert_eq!(
            d.facts[0].help.as_deref(),
            Some(super::super::off_hint(PowerControl::Stop))
        );
        let suspended = detail(&powered("local:b", "suspend", Some("suspended"), true));
        assert_eq!(suspended.facts[0].value, "Stopped");
        assert!(
            suspended.facts[0]
                .help
                .as_deref()
                .unwrap()
                .starts_with("Suspended in memory")
        );
        let ids: Vec<DetailActionId> = d.actions.iter().map(|a| a.id).collect();
        assert_eq!(
            ids,
            [
                DetailActionId::Teleport,
                DetailActionId::Pip,
                DetailActionId::Share,
                DetailActionId::Power,
                DetailActionId::Delete,
                DetailActionId::Open
            ]
        );
    }

    #[test]
    fn no_power_button_where_nothing_can_be_turned_off() {
        // No control (a cloud Space, one added by address).
        let mut s = powered("cloud:a", "", None, true);
        assert!(s.power.is_none() && power_button(&s).is_none());
        assert!(
            !detail(&s)
                .actions
                .iter()
                .any(|a| a.id == DetailActionId::Power)
        );
        // Being deleted, or being created.
        s = powered("local:a", "suspend", Some("running"), true);
        s.status = SpaceStatus::Deleting;
        assert!(power_button(&s).is_none());
        s = powered("local:a", "suspend", Some("running"), true);
        s.progress = Some(crate::model::SpaceProgress {
            phase: "booting".into(),
            permille: 500,
            label: "Starting".into(),
            error: None,
            transfer: None,
            cancellable: true,
            cancelling: false,
            retrying: false,
            fix: None,
        });
        assert!(power_button(&s).is_none());
    }

    #[test]
    fn a_download_status_has_one_measure_of_progress() {
        let mut s = powered("pending:1", "", None, false);
        s.power = None;
        s.status = SpaceStatus::Provisioning;
        let progress = |transfer: Option<&str>| crate::model::SpaceProgress {
            phase: "pulling".into(),
            permille: 580,
            label: "Downloading image\u{2026}".into(),
            error: None,
            transfer: transfer.map(str::to_string),
            cancellable: true,
            cancelling: false,
            retrying: false,
            fix: None,
        };
        // Bytes known: the bytes line says how far, not a second percentage.
        s.progress = Some(progress(Some("15.2 of 22.2 GB \u{b7} 107 MB/s")));
        let d = detail(&s);
        assert_eq!(d.facts[0].value, "Downloading image\u{2026}");
        assert_eq!(
            d.progress_text.as_deref(),
            Some("15.2 of 22.2 GB \u{b7} 107 MB/s")
        );
        // No bytes: the percentage is all there is.
        s.progress = Some(progress(None));
        assert_eq!(detail(&s).facts[0].value, "Downloading image\u{2026} 58%");
    }

    #[test]
    fn a_power_action_waits_shows_progress_and_fails_inline() {
        use super::super::creating::{CreateAction, CreatesState, compose, reduce, settle};
        let registry = vec![powered("local:a", "suspend", Some("running"), true)];
        let start = |on| CreateAction::PowerStart {
            id: "local:a".into(),
            on,
            now: 1,
        };
        let st = reduce(&CreatesState::default(), &start(false));
        let row = |st: &CreatesState| {
            sidebar(&compose(&registry, st), "", "").sections[0].rows[0].clone()
        };
        let b = row(&st).power.unwrap();
        assert_eq!(
            (english(&b.help).as_str(), b.busy, b.enabled),
            ("Suspending\u{2026}", true, false)
        );
        assert_eq!(row(&st).status_text.code, "spaces.status.suspending");
        // A second press, or one on a Space being deleted, does nothing.
        assert_eq!(reduce(&st, &start(true)), st);
        let deleting = reduce(
            &CreatesState::default(),
            &CreateAction::DeleteStart {
                id: "local:a".into(),
                now: 1,
            },
        );
        assert_eq!(reduce(&deleting, &start(false)), deleting);
        // It fails: why, inline, and the button works again.
        let failed = reduce(
            &st,
            &CreateAction::PowerFail {
                id: "local:a".into(),
                error: "docker: not running".into(),
            },
        );
        let r = row(&failed);
        assert_eq!(
            r.power.as_ref().map(|b| (b.enabled, b.busy)),
            Some((true, false))
        );
        assert_eq!(
            r.trailing.as_deref(),
            Some("Could not turn it off: docker: not running")
        );
        assert_eq!(
            detail(&compose(&registry, &failed)[0])
                .power_error
                .as_deref(),
            Some("Could not turn it off: docker: not running")
        );
        // Done: still Suspending until the registry shows it off.
        let done = reduce(
            &st,
            &CreateAction::PowerDone {
                id: "local:a".into(),
            },
        );
        assert_eq!(settle(&done, &registry), done);
        let off = vec![powered("local:a", "suspend", Some("suspended"), false)];
        assert!(settle(&done, &off).powering.is_empty());
        // Gone from the registry: forgotten.
        assert!(settle(&done, &[]).powering.is_empty());
    }
}
