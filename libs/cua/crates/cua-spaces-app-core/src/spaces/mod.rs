// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Spaces: the SDK registry's rows as Spaces, their names, the MRU order,
//! the Space list state machine ([`roster`]) and the main window's sidebar
//! and detail ([`sidebar`]) with its Stream section ([`stream`]) and the
//! cover over its live desktop ([`cover`]).
//!
//! Every location (this Mac, added by address, relay) arrives
//! through one `list_spaces` roster; the SDK owns lifecycle and the spacesd
//! handshake, this module only turns its rows into what the shells draw.

pub mod access;
pub mod cover;
pub mod creating;
pub mod roster;
pub mod sidebar;
pub mod stream;

use crate::model::{
    PowerControl, Space, SpaceOs, SpacePower, SpaceProvider, SpaceRow, SpaceSdkRef, SpaceStatus,
    ThumbnailScene, normalize_arch,
};
use crate::util::{collate, parse_rfc3339_ms};
use serde::{Deserialize, Serialize};

/// Thumbnail refresh cadence for visible running tiles.
pub const THUMBNAIL_INTERVAL_MS: u64 = 3_000;
/// Registry refresh cadence while a Spaces surface is open.
pub const REFRESH_MS: u64 = 10_000;
/// Long edge of tile thumbnails, in pixels.
pub const THUMBNAIL_MAX_DIMENSION: u32 = 480;

/// spacesd feature names the shells key on.
pub mod feature {
    /// The whole desktop streams.
    pub const DESKTOP_STREAM: &str = "desktop_stream";
    /// Single windows stream.
    pub const WINDOW_STREAM: &str = "window_stream";
    /// Desktop audio.
    pub const AUDIO_DESKTOP: &str = "audio.desktop";
    /// Network hotspot.
    pub const HOTSPOT: &str = "hotspot";
}

/// Whether the Space's spacesd reported `feature`.
pub fn has_feature(space: &Space, feature: &str) -> bool {
    space
        .sdk
        .as_ref()
        .is_some_and(|s| s.features.iter().any(|f| f == feature))
}

/// The location word a Space id names (`cloud:<name>`, `local:<name>`,
/// `direct:<host:port>`, `relay:<id>`, or the legacy `space://<loc>/...`).
pub fn provider_of_id(id: &str) -> Option<SpaceProvider> {
    let word = if let Some(rest) = id.strip_prefix("space://") {
        let end = rest.find('/')?;
        &rest[..end]
    } else {
        let end = id.find(':')?;
        &id[..end]
    };
    if word.is_empty() || !word.bytes().all(|b| b.is_ascii_lowercase()) {
        return None;
    }
    SpaceProvider::parse(word)
}

/// A row's location word as a provider (`direct` for unknown words).
pub fn normalize_provider(word: &str) -> SpaceProvider {
    SpaceProvider::parse(word).unwrap_or(SpaceProvider::Direct)
}

/// The placeholder scene for an OS.
pub fn scene_for_os(os: SpaceOs) -> ThumbnailScene {
    match os {
        SpaceOs::Macos => ThumbnailScene::MacDesktop,
        SpaceOs::Windows => ThumbnailScene::WindowsDesktop,
        SpaceOs::Linux => ThumbnailScene::LinuxTerminal,
        SpaceOs::Unknown => ThumbnailScene::Blank,
    }
}

/// The name as the user typed it, trimmed: "qa-gui-linux-local" stays
/// "qa-gui-linux-local", so it matches what they typed and what `cua spaces
/// ls` prints. (It used to title-case dashed names, which made a typed name
/// unrecognisable.)
pub fn display_name(name: &str) -> String {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        name.to_string()
    } else {
        trimmed.to_string()
    }
}

fn is_container_hostname(name: &str) -> bool {
    name.len() == 12
        && name
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The name to show. A container's spacesd reports its hostname (12 hex
/// digits), and a host that knows no name yet (a create that just finished)
/// sends the id itself, so the id's name (`local:<name>`, `cloud:<name>`,
/// `relay:<machine>/<name>`) wins then: "space-51e8a1e198", never
/// "local:space-51e8a1e198".
pub fn name_of(id: &str, name: &str) -> String {
    let from_id = id
        .strip_prefix("local:")
        .or_else(|| id.strip_prefix("cloud:"))
        .or_else(|| {
            id.strip_prefix("relay:")
                .and_then(|rest| rest.split_once('/'))
                .map(|(_, name)| name)
        })
        .filter(|rest| !rest.is_empty());
    if let Some(from_id) = from_id
        && (name.is_empty() || name == id || is_container_hostname(name))
    {
        return from_id.to_string();
    }
    if name.is_empty() {
        id.to_string()
    } else {
        name.to_string()
    }
}

fn provider_label(p: SpaceProvider) -> &'static str {
    match p {
        SpaceProvider::Local => "This Mac",
        SpaceProvider::Direct => "Direct",
        SpaceProvider::Relay => "My machines",
    }
}

fn detail_for(row: &SpaceRow, status: SpaceStatus) -> String {
    if status == SpaceStatus::Suspended {
        // Turned off on purpose: said so, not "Unreachable".
        if let Some(power) = power_of_row(row).filter(|p| {
            matches!(
                row.power_state.as_deref(),
                Some("suspended") | Some("stopped")
            ) && p.off
        }) {
            return off_text(&power);
        }
        return match &row.error {
            Some(e) if !e.is_empty() => format!("Unreachable \u{b7} {e}"),
            _ => "Unreachable".into(),
        };
    }
    match normalize_provider(&row.provider) {
        SpaceProvider::Direct => row
            .id
            .strip_prefix("space://direct/")
            .or_else(|| row.id.strip_prefix("direct:"))
            .unwrap_or(&row.id)
            .to_string(),
        // A Space in your cloud: where it runs ("AWS · us-west-2").
        SpaceProvider::Relay if cloud_place_of(row).is_some() => {
            cloud_place_of(row).unwrap_or_default().to_string()
        }
        SpaceProvider::Relay => match row.host.as_deref().filter(|h| !h.is_empty()) {
            Some(host) => format!(
                "On {}",
                row.host_name
                    .as_deref()
                    .filter(|n| !n.is_empty())
                    .unwrap_or(host)
            ),
            None => "My machines".into(),
        },
        p => provider_label(p).into(),
    }
}

/// A Space in your cloud's account and region in words, when it is one.
fn cloud_place_of(row: &SpaceRow) -> Option<&str> {
    row.cloud
        .as_deref()
        .filter(|c| !c.trim().is_empty())
        .map(|c| {
            row.cloud_place
                .as_deref()
                .filter(|p| !p.trim().is_empty())
                .unwrap_or(c)
        })
}

/// Maps one registry row onto a Space. `now` stands in for a missing
/// `added_at`.
pub fn row_to_space(row: &SpaceRow, now: i64) -> Space {
    let os = row.os.unwrap_or(SpaceOs::Unknown);
    let power = power_of_row(row);
    // Turned off as the SDK recorded it: not running, whatever a probe
    // that raced the turn-off said.
    let recorded_off = matches!(
        row.power_state.as_deref(),
        Some("suspended") | Some("stopped")
    );
    let status = if row.reachable && !(power.is_some() && recorded_off) {
        SpaceStatus::Running
    } else {
        SpaceStatus::Suspended
    };
    let added = row.added_at.as_deref().and_then(parse_rfc3339_ms);
    let provider = normalize_provider(&row.provider);
    let text = |v: &Option<String>| v.clone().filter(|v| !v.trim().is_empty());
    let (os_name, os_pretty_name, image) = (
        (os != SpaceOs::Unknown)
            .then(|| text(&row.os_name))
            .flatten(),
        (os != SpaceOs::Unknown)
            .then(|| text(&row.os_pretty_name))
            .flatten(),
        text(&row.image),
    );
    // Until the Space reports its OS, the catalog's distribution for its
    // image names it ("Omarchy", not "Linux").
    let distro = match (&os_name, &os_pretty_name) {
        (None, None) if os != SpaceOs::Unknown => {
            image.as_deref().and_then(crate::wizard::image_distro)
        }
        _ => None,
    };
    let access = access::access_of(row, power.is_some());
    Space {
        id: row.id.clone(),
        // Renamed: the name it was given, as given.
        name: text(&row.display_name).unwrap_or_else(|| display_name(&name_of(&row.id, &row.name))),
        os,
        status,
        detail: detail_for(row, status),
        last_used_at: added.unwrap_or(now),
        started_at: added,
        scene: scene_for_os(os),
        size: None,
        region: None,
        provider: Some(provider),
        sdk: Some(SpaceSdkRef {
            features: row.features.clone(),
            spacesd_version: row.spacesd_version.clone(),
            reachable: row.reachable,
            error: row.error.clone(),
        }),
        os_name: os_name.or_else(|| distro.as_ref().map(|d| d.name.clone())),
        progress: None,
        os_pretty_name: os_pretty_name.or_else(|| distro.map(|d| d.name)),
        kind: row
            .kind
            .or_else(|| image.as_deref().and_then(crate::wizard::image_kind)),
        arch: row
            .arch
            .as_deref()
            .and_then(normalize_arch)
            .map(str::to_string)
            .or_else(|| image.as_deref().and_then(single_arch)),
        image,
        image_digest: row.image_digest.clone().filter(|v| !v.trim().is_empty()),
        host: text(&row.host),
        host_name: text(&row.host_name),
        power,
        cloud: text(&row.cloud),
        cloud_place: cloud_place_of(row).map(str::to_string),
        cloud_delete: text(&row.cloud).and(text(&row.cloud_delete)),
        access: Some(access),
        hidden: row.hidden,
        parent: row.parent.clone(),
    }
}

/// A row's power: its control, and off when the SDK recorded it suspended
/// or stopped, or when it does not answer and no state was recorded (a
/// Space one of your machines provides is unreachable while it is off).
fn power_of_row(row: &SpaceRow) -> Option<SpacePower> {
    let control = row.power.as_deref().and_then(PowerControl::parse)?;
    let state = row.power_state.as_deref().filter(|s| !s.trim().is_empty());
    let off =
        matches!(state, Some("suspended") | Some("stopped")) || (state.is_none() && !row.reachable);
    Some(SpacePower {
        control,
        off,
        turning_on: None,
        error: None,
        stop_reason: row
            .stop_reason
            .clone()
            .filter(|r| off && !r.trim().is_empty()),
    })
}

/// What an off Space is called: "Stopped", however it turned off, so the
/// header, the Details and every host say one word. How it is off
/// (suspended in memory, or shut down) is [`off_hint`].
pub fn off_label(_control: PowerControl) -> &'static str {
    "Stopped"
}

/// [`off_label`], and why when it stopped without being asked to:
/// "Stopped: out of memory".
pub fn off_text(power: &SpacePower) -> String {
    match power
        .stop_reason
        .as_deref()
        .filter(|r| !r.trim().is_empty())
    {
        Some(why) => format!("{}: {why}", off_label(power.control)),
        None => off_label(power.control).into(),
    }
}

/// [`off_text`] as a message: `spaces.status.stopped`, or
/// `spaces.status.stopped_reason` with the `reason`.
pub fn off_msg(power: &SpacePower) -> crate::message::Msg {
    use crate::message::Msg;
    match power
        .stop_reason
        .as_deref()
        .filter(|r| !r.trim().is_empty())
    {
        Some(why) => Msg::new("spaces.status.stopped_reason").with("reason", why),
        None => Msg::new("spaces.status.stopped"),
    }
}

/// How a stopped Space is off, for the Status fact's tooltip.
pub fn off_hint(control: PowerControl) -> &'static str {
    match control {
        PowerControl::Suspend => {
            "Suspended in memory: it picks up where it left off when you start it."
        }
        PowerControl::Stop => "Shut down: its disk is kept, anything unsaved was lost.",
    }
}

/// The one platform the catalog lists for `image`, if it lists one.
fn single_arch(image: &str) -> Option<String> {
    match crate::wizard::image_arch(image).as_slice() {
        [one] => normalize_arch(one).map(str::to_string),
        _ => None,
    }
}

/// Maps a whole roster.
pub fn rows_to_spaces(rows: &[SpaceRow], now: i64) -> Vec<Space> {
    rows.iter().map(|r| row_to_space(r, now)).collect()
}

/// Most recently used first, then by name.
pub fn sort_by_mru(spaces: &[Space]) -> Vec<Space> {
    let mut out = spaces.to_vec();
    out.sort_by(|a, b| {
        b.last_used_at
            .cmp(&a.last_used_at)
            .then_with(|| collate(&a.name, &b.name))
    });
    out
}

/// Marks `id` used at `now`. Unknown ids are a no-op.
pub fn touch_space(spaces: &[Space], id: &str, now: i64) -> Vec<Space> {
    spaces
        .iter()
        .map(|s| {
            if s.id == id {
                Space {
                    last_used_at: now,
                    ..s.clone()
                }
            } else {
                s.clone()
            }
        })
        .collect()
}

/// Spaces that count as active (running, waiting for approval, starting).
pub fn count_active(spaces: &[Space]) -> u32 {
    spaces
        .iter()
        .filter(|s| {
            matches!(
                s.status,
                SpaceStatus::Running | SpaceStatus::Approval | SpaceStatus::Provisioning
            )
        })
        .count() as u32
}

/// A machine's own desktop or host entry, not a Space: This machine
/// (`this-mac`, and any row reported as `Local`), one of your machines
/// sharing its own desktop over the relay (`relay:<machine>` with no host
/// above it), or a direct host added by address that advertises
/// `host_spaces` (`direct:<addr>` with no host above it). They belong with
/// the machines (the sidebar's This Mac, Connected and My machines, the web
/// UI's Machines page), not in the count of Spaces; the web UI's
/// `isMachineDesktop` is the same rule.
pub fn is_machine_desktop(space: &Space) -> bool {
    if space.id == crate::host::THIS_MACHINE_ID || space.status == SpaceStatus::Local {
        return true;
    }
    if crate::machines::is_direct_host(space) {
        return true;
    }
    if space.provider != Some(SpaceProvider::Relay) || space.host.is_some() {
        return false;
    }
    space
        .id
        .strip_prefix("relay:")
        .is_some_and(|own| !own.is_empty() && !own.contains('/') && !own.starts_with("space-"))
}

/// Whether `space` is the desktop or host entry of one of your other
/// machines, reached through the relay (`relay:<machine>`, no host above
/// it) or as a direct host (`direct:<addr>` advertising `host_spaces`, no
/// host above it): a machine's own entry that is not This machine's. A
/// Space the machine provides is a Space, not this.
pub fn is_remote_desktop(space: &Space) -> bool {
    is_machine_desktop(space)
        && (space.id.starts_with("relay:") || crate::machines::is_direct_host(space))
}

/// Whether a machine's desktop can be opened right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DesktopAvailability {
    /// The machine answers and says it shares its desktop.
    Available,
    /// The machine does not answer, or has not said what it shares.
    Offline,
    /// The machine answers but does not share its desktop (it only
    /// provides Spaces, or shares neither), or its owner stopped sharing
    /// it with you.
    NotShared,
}

/// Whether the other machine's desktop `space` can be opened: the machine
/// answers and its features say it streams its desktop
/// ([`feature::DESKTOP_STREAM`]). Without that evidence there is no
/// desktop to list, so a machine that has not said what it shares stays
/// out, as before (#5190).
pub fn desktop_availability(space: &Space) -> DesktopAvailability {
    if crate::machines::says_stopped_sharing(space) || sidebar::shares_desktop(space) == Some(false)
    {
        return DesktopAvailability::NotShared;
    }
    match &space.sdk {
        Some(sdk) if sdk.reachable && has_feature(space, feature::DESKTOP_STREAM) => {
            DesktopAvailability::Available
        }
        _ => DesktopAvailability::Offline,
    }
}

/// The Spaces the user can open, in `spaces`' order: every Space, and the
/// desktops of your other machines while they are there to open
/// ([`desktop_availability`] is `Available`): a shared desktop is a Space.
/// Not a hidden Space ([`Space::hidden`]: the home warming for Home's prompt
/// box, until a person writes into it). Not This machine, even while it provides Spaces, and not a machine that
/// has no desktop to open (it only provides Spaces, is off or has not
/// answered): the notch listed those as if they were Spaces (#5190). A Space a machine
/// provides is listed. The notch's tiles list these (and the desktops a
/// person pinned, [`crate::notch::tiles_matching`]); its tab and the menu
/// bar item count the ones that are on ([`on_count`]).
pub fn openable_spaces(spaces: &[Space]) -> Vec<Space> {
    spaces
        .iter()
        .filter(|s| !s.hidden)
        .filter(|s| {
            !is_machine_desktop(s)
                || (is_remote_desktop(s)
                    && desktop_availability(s) == DesktopAvailability::Available)
        })
        .cloned()
        .collect()
}

/// How many [`openable_spaces`] there are (the open notch's tiles), on or
/// not; the tab counts only the ones that are on ([`on_count`]).
pub fn openable_count(spaces: &[Space]) -> u32 {
    openable_spaces(spaces).len() as u32
}

/// Whether `space` is on or on its way up: running (an agent waiting for
/// approval included), being created or started, or being turned on. A
/// stopped or suspended Space, one whose create failed and one being
/// deleted are not.
pub fn is_on(space: &Space) -> bool {
    if space.progress.as_ref().is_some_and(|p| p.error.is_some()) {
        return false;
    }
    let turning_on = space
        .power
        .as_ref()
        .is_some_and(|p| p.turning_on == Some(true));
    match space.status {
        SpaceStatus::Running | SpaceStatus::Approval | SpaceStatus::Provisioning => true,
        SpaceStatus::Suspended => turning_on,
        SpaceStatus::Local | SpaceStatus::Deleting => false,
    }
}

/// How many [`openable_spaces`] are on or starting ([`is_on`]): the notch
/// tab's and the menu bar item's number. Stopped Spaces still show as
/// tiles in the open notch (they take drops), but they are not counted.
pub fn on_count(spaces: &[Space]) -> u32 {
    openable_spaces(spaces).iter().filter(|s| is_on(s)).count() as u32
}

/// The menu bar item's status line for [`on_count`] Spaces ("No Spaces
/// running", "1 Space running", "3 Spaces running").
pub fn on_status_line(on: u32) -> String {
    match on {
        0 => "No Spaces running".into(),
        1 => "1 Space running".into(),
        n => format!("{n} Spaces running"),
    }
}

/// The three ambient status dots.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AmbientDots {
    /// Any Space running or starting.
    pub running: bool,
    /// Any Space waiting for approval.
    pub approval: bool,
    /// Any Space suspended.
    pub suspended: bool,
    /// Any agent actively working.
    pub agent_active: bool,
}

/// The ambient dots for a list.
pub fn ambient_dots(spaces: &[Space]) -> AmbientDots {
    let has = |st: SpaceStatus| spaces.iter().any(|s| s.status == st);
    AmbientDots {
        running: has(SpaceStatus::Running) || has(SpaceStatus::Provisioning),
        approval: has(SpaceStatus::Approval),
        suspended: has(SpaceStatus::Suspended),
        agent_active: has(SpaceStatus::Running),
    }
}

/// The menu bar item's status line ("No Spaces", "1 Space", "3 Spaces").
pub fn status_line(spaces: u32) -> String {
    match spaces {
        0 => "No Spaces".into(),
        1 => "1 Space".into(),
        n => format!("{n} Spaces"),
    }
}

/// How far the Space list read got (the SDK's `Spaces.list_known`), and
/// how many Spaces it listed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ListViewInput {
    /// The list was read at least once: before that nothing is known, not
    /// even this machine's Spaces.
    pub loaded: bool,
    /// Some of the account's computers have not answered yet.
    pub incomplete: bool,
    /// How many computers are still being reached (0 when unknown).
    pub reaching: u32,
    /// Spaces listed now.
    pub count: u32,
}

/// What the Spaces page shows besides the Spaces themselves.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListView {
    /// "Create your first Space": only when the list is complete and has no
    /// Space. A list still loading, or with computers still answering, is
    /// not empty yet (an app update restarting the daemon must not show it).
    pub empty: bool,
    /// One quiet line where the Spaces go while the list is not complete
    /// ("Reaching 6 computers…"), below what is known so far.
    pub reaching_line: Option<String>,
}

/// The Spaces page's empty state and "Reaching N computers…" line, for
/// every shell.
pub fn list_view(input: ListViewInput) -> ListView {
    let reaching_line = if !input.loaded {
        Some("Loading Spaces…".to_string())
    } else if input.incomplete {
        Some(match input.reaching {
            0 => "Reaching your computers…".to_string(),
            1 => "Reaching 1 computer…".to_string(),
            n => format!("Reaching {n} computers…"),
        })
    } else {
        None
    };
    ListView {
        empty: input.loaded && !input.incomplete && input.count == 0,
        reaching_line,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_empty_page_shows_only_for_a_complete_list() {
        let v = |loaded, incomplete, reaching, count| {
            list_view(ListViewInput {
                loaded,
                incomplete,
                reaching,
                count,
            })
        };
        // Not read yet: never empty, one quiet line.
        assert_eq!(
            v(false, false, 0, 0),
            ListView {
                empty: false,
                reaching_line: Some("Loading Spaces…".into())
            }
        );
        // Computers still answering: never empty, even with no Space yet.
        assert_eq!(
            v(true, true, 6, 0),
            ListView {
                empty: false,
                reaching_line: Some("Reaching 6 computers…".into())
            }
        );
        assert_eq!(
            v(true, true, 1, 2).reaching_line.as_deref(),
            Some("Reaching 1 computer…")
        );
        assert_eq!(
            v(true, true, 0, 0).reaching_line.as_deref(),
            Some("Reaching your computers…")
        );
        assert!(!v(true, true, 3, 0).empty);
        // Complete: empty only with no Space, and no line.
        assert_eq!(
            v(true, false, 0, 0),
            ListView {
                empty: true,
                reaching_line: None
            }
        );
        assert_eq!(v(true, false, 0, 2), ListView::default());
    }

    fn row() -> SpaceRow {
        SpaceRow {
            hidden: false,
            parent: None,
            id: "space://direct/10.0.0.5:3211".into(),
            name: "brave-otter".into(),
            display_name: None,
            provider: "direct".into(),
            spacesd_version: "0.4.0".into(),
            features: vec!["desktop_stream".into(), "window_stream".into()],
            added_at: Some("2026-08-30T12:00:00Z".into()),
            os: Some(SpaceOs::Linux),
            os_name: Some("Ubuntu".into()),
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
        }
    }

    /// The home that warms for Home's prompt box (the daemon marks it
    /// `hidden`) is in no top bar view: not the menu bar item's count, the
    /// notch's tab or its tiles. The first message makes it appear (the
    /// daemon clears the mark); a home the record did not prepare is never
    /// hidden; the core's own listing keeps the row, marked.
    #[test]
    fn a_warming_home_is_in_no_top_bar_view_until_the_first_message() {
        use crate::prepare;
        let running = |id: &str, hidden: bool| SpaceRow {
            id: id.into(),
            name: id.trim_start_matches("local:").into(),
            provider: "local".into(),
            hidden,
            ..row()
        };
        let counted = |rows: &[SpaceRow]| {
            let spaces = rows_to_spaces(rows, 0);
            let menu = crate::window::menu(&crate::window::MenuInput {
                spaces: spaces.clone(),
                ..Default::default()
            });
            (
                on_count(&spaces),
                menu[0].label.clone(),
                crate::notch::tab(&spaces).count,
                openable_spaces(&spaces).len(),
                spaces.len(),
            )
        };

        // The app prepares the home: the record names it, the daemon marks it.
        let state = prepare::State {
            wanted: true,
            home_space_id: Some("local:home-claude-code".into()),
            ..Default::default()
        };
        assert_eq!(
            prepare::hidden_spaces(&state),
            ["local:home-claude-code".to_string()]
        );
        let warming = [
            running("local:home-claude-code", true),
            running("local:other", false),
        ];
        let tile_ids = |rows: &[SpaceRow]| -> Vec<String> {
            crate::notch::tiles(&rows_to_spaces(rows, 0), None)
                .into_iter()
                .map(|t| t.id)
                .collect()
        };
        assert!(!tile_ids(&warming).contains(&"local:home-claude-code".to_string()));
        let (on, line, tab, tiles, all) = counted(&warming);
        assert_eq!(
            (on, line.as_str(), tab.as_str(), tiles),
            (1, "1 Space running", "1", 1)
        );
        assert_eq!(all, 2, "the core's listing keeps the hidden row");
        assert!(rows_to_spaces(&warming, 0)[0].hidden);
        assert!(
            !openable_spaces(&rows_to_spaces(&warming, 0))
                .iter()
                .any(|s| s.id == "local:home-claude-code")
        );

        // The first message: the record says asked, the daemon clears the mark.
        let asked = prepare::State {
            asked_ms: Some(5),
            ..state
        };
        assert!(prepare::hidden_spaces(&asked).is_empty());
        let shown = [
            running("local:home-claude-code", false),
            running("local:other", false),
        ];
        assert!(tile_ids(&shown).contains(&"local:home-claude-code".to_string()));
        let (on, line, tab, tiles, _) = counted(&shown);
        assert_eq!(
            (on, line.as_str(), tab.as_str(), tiles),
            (2, "2 Spaces running", "2", 2)
        );

        // A home of the same name the record did not prepare is not hidden.
        let (on, ..) = counted(&[running("local:home-claude-code", false)]);
        assert_eq!(on, 1);
        assert!(prepare::hidden_spaces(&prepare::State::default()).is_empty());
    }

    #[test]
    fn a_renamed_space_shows_its_new_name_and_keeps_its_id() {
        let renamed = row_to_space(
            &SpaceRow {
                display_name: Some("design-review".into()),
                ..row()
            },
            0,
        );
        assert_eq!(renamed.name, "design-review");
        assert_eq!(renamed.id, row().id);
        // No rename (or an empty one): the name it was created with.
        for none in [None, Some("  ".to_string())] {
            let space = row_to_space(
                &SpaceRow {
                    display_name: none,
                    ..row()
                },
                0,
            );
            assert_eq!(space.name, "brave-otter");
        }
    }

    #[test]
    fn a_typed_name_keeps_its_dashes() {
        assert_eq!(display_name("brave-otter"), "brave-otter");
        assert_eq!(display_name("  qa-gui-linux-local "), "qa-gui-linux-local");
        assert_eq!(display_name("gamma-4 Mac Studio"), "gamma-4 Mac Studio");
        assert_eq!(display_name("studio.local:7400"), "studio.local:7400");
    }

    #[test]
    fn unknown_os_stays_neutral_across_the_roster_and_details() {
        let space = row_to_space(
            &SpaceRow {
                // A Space a machine provides (the machine itself is no tile).
                id: "relay:space-0a1b2c3d".into(),
                provider: "relay".into(),
                os: None,
                // Neither stale names nor a known image may invent an OS.
                os_pretty_name: Some("Ubuntu old".into()),
                image: Some("linux:24.04".into()),
                ..row()
            },
            0,
        );
        assert_eq!(space.os.label(), "Unknown");
        assert_eq!(space.scene, ThumbnailScene::Blank);
        assert_eq!(space.os_name, None);
        assert_eq!(space.os_pretty_name, None);
        assert_eq!(sidebar::system_text(&space), "Unknown");
        let tile = crate::notch::tiles(std::slice::from_ref(&space), None).remove(0);
        assert_eq!(tile.symbol, "computer");
        assert!(tile.label.contains("Unknown"), "{}", tile.label);
        assert!(crate::notch::os_icon_svg("computer").is_some());
        assert_eq!(
            crate::notch::os_icon_system_symbol("computer"),
            Some("desktopcomputer")
        );
        let mut future = serde_json::to_value(&space).unwrap();
        future["os"] = "future-os".into();
        assert_eq!(
            serde_json::from_value::<Space>(future).unwrap().os,
            SpaceOs::Unknown
        );
        for (os, label, icon) in [
            (SpaceOs::Macos, "macOS", "os-macos"),
            (SpaceOs::Windows, "Windows", "os-windows"),
            (SpaceOs::Linux, "Linux", "os-linux"),
        ] {
            let known = row_to_space(
                &SpaceRow {
                    os: Some(os),
                    os_name: None,
                    os_pretty_name: None,
                    ..row()
                },
                0,
            );
            assert_eq!(sidebar::system_text(&known), label);
            assert_eq!(crate::notch::os_icon(known.os, None), icon);
        }
    }

    #[test]
    fn maps_a_reachable_row() {
        let s = row_to_space(&row(), 1_000);
        assert_eq!(s.name, "brave-otter");
        assert_eq!(s.status, SpaceStatus::Running);
        assert_eq!(s.detail, "10.0.0.5:3211");
        assert_eq!(s.last_used_at, 1_788_091_200_000);
        assert!(has_feature(&s, feature::DESKTOP_STREAM));
    }

    #[test]
    fn unreachable_is_suspended_with_reason() {
        let s = row_to_space(
            &SpaceRow {
                reachable: false,
                error: Some("timed out".into()),
                ..row()
            },
            5,
        );
        assert_eq!(s.status, SpaceStatus::Suspended);
        assert!(s.detail.contains("timed out"));
    }

    #[test]
    fn direct_and_local_rows() {
        let d = row_to_space(
            &SpaceRow {
                id: "space://direct/10.0.0.5:3211".into(),
                name: "10.0.0.5:3211".into(),
                provider: "direct".into(),
                os: None,
                added_at: None,
                ..row()
            },
            42,
        );
        assert_eq!(d.os.label(), "Unknown");
        assert_eq!(d.detail, "10.0.0.5:3211");
        assert_eq!(d.name, "10.0.0.5:3211");
        assert_eq!(d.last_used_at, 42);
        let hex = row_to_space(
            &SpaceRow {
                id: "local:demo-box".into(),
                name: "0123456789ab".into(),
                provider: "local".into(),
                ..row()
            },
            0,
        );
        assert_eq!(hex.name, "demo-box");
        assert_eq!(hex.detail, "This Mac");
    }

    #[test]
    fn a_name_that_is_the_id_shows_the_ids_name() {
        // A host answers a create it can't list yet with the id as its name
        // (CUA-1672: "local:space-51e8a1e198 is ready").
        assert_eq!(
            name_of("local:space-51e8a1e198", "local:space-51e8a1e198"),
            "space-51e8a1e198"
        );
        assert_eq!(
            name_of("cloud:brave-otter", "cloud:brave-otter"),
            "brave-otter"
        );
        assert_eq!(
            name_of("relay:m-mini/space-1", "relay:m-mini/space-1"),
            "space-1"
        );
        assert_eq!(name_of("relay:m-mini/space-1", ""), "space-1");
        // A typed name, and ids with no name in them, stay as they are.
        assert_eq!(name_of("local:space-1", "Aurora"), "Aurora");
        assert_eq!(name_of("relay:b695", ""), "relay:b695");
        assert_eq!(name_of("relay:b695", "relay:b695"), "relay:b695");
        assert_eq!(name_of("space://relay/abc", ""), "space://relay/abc");
        let space = row_to_space(
            &SpaceRow {
                id: "local:space-51e8a1e198".into(),
                name: "local:space-51e8a1e198".into(),
                provider: "local".into(),
                ..row()
            },
            0,
        );
        assert_eq!(space.name, "space-51e8a1e198");
        assert_eq!(space.id, "local:space-51e8a1e198");
    }

    #[test]
    fn ids_name_their_provider() {
        assert_eq!(provider_of_id("cloud:x"), None, "Cua Cloud has ended");
        assert_eq!(
            provider_of_id("space://relay/abc"),
            Some(SpaceProvider::Relay)
        );
        assert_eq!(provider_of_id("weird:x"), None);
        assert_eq!(provider_of_id("nocolon"), None);
    }

    #[test]
    fn mru_puts_the_most_recent_first() {
        let mk = |id: &str, t: i64| Space {
            hidden: false,
            parent: None,
            id: id.into(),
            name: id.into(),
            os: SpaceOs::Linux,
            status: SpaceStatus::Running,
            detail: String::new(),
            last_used_at: t,
            started_at: None,
            scene: ThumbnailScene::LinuxTerminal,
            size: None,
            region: None,
            provider: None,
            sdk: None,
            os_name: None,
            progress: None,
            os_pretty_name: None,
            image: None,
            image_digest: None,
            kind: None,
            arch: None,
            host: None,
            host_name: None,
            power: None,
            cloud: None,
            cloud_place: None,
            cloud_delete: None,
            access: None,
        };
        let sorted = sort_by_mru(&[mk("a", 10), mk("c", 1), mk("b", 20)]);
        let ids: Vec<_> = sorted.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, ["b", "a", "c"]);
    }

    /// The menu bar's count and the notch tab leave out the machines that
    /// provide Spaces: This machine while it hosts, and one of your machines
    /// sharing its own desktop over the relay (`relay:<machine>`, no host).
    /// One real Space read "3 Spaces" before (This machine, the Space and
    /// the other Mac); a Space a machine provides still counts.
    #[test]
    fn the_count_leaves_out_the_machines_that_provide_spaces() {
        use crate::host::{HostSummaryInput, this_machine_space};
        let hosting = HostSummaryInput {
            configured: true,
            service_running: true,
            sharing: true,
            ..Default::default()
        };
        let this_mac = this_machine_space(Some(&hosting), 0, SpaceOs::Macos);
        assert_eq!(this_mac.status, SpaceStatus::Local);
        let mut local = row();
        local.id = "local:fbd1".into();
        local.provider = "local".into();
        let mut machine = row();
        machine.id = "relay:96fedb7e1be65c3d31fa18587febde2c".into();
        machine.name = "Studio".into();
        machine.provider = "relay".into();
        machine.reachable = false;
        let mut provided = row();
        provided.id = "relay:space-ca12d6d23907f387".into();
        provided.provider = "relay".into();
        provided.host = Some("96fedb7e1be65c3d31fa18587febde2c".into());
        let mut named = row();
        named.id = "relay:mac-mini/release-checks".into();
        named.provider = "relay".into();
        named.host = Some("mac-mini".into());

        let rows = |rs: &[&SpaceRow]| {
            let mut out = vec![this_mac.clone()];
            out.extend(rs.iter().map(|r| row_to_space(r, 0)));
            out
        };
        // This machine hosting, nothing else: no Spaces.
        assert_eq!(openable_count(&rows(&[])), 0);
        assert!(is_machine_desktop(&this_mac));
        // One Space, This machine hosting, another Mac on the relay: 1.
        let roster = rows(&[&local, &machine]);
        assert!(is_machine_desktop(&roster[2]));
        assert_eq!(openable_count(&roster), 1);
        assert_eq!(crate::notch::tab(&roster).count, "1");
        // The Spaces that other Mac provides count.
        assert_eq!(
            openable_count(&rows(&[&local, &machine, &provided, &named])),
            3
        );
        // This machine not hosting is not a Space either.
        let idle = this_machine_space(None, 0, SpaceOs::Macos);
        assert!(is_machine_desktop(&idle));
        assert_eq!(openable_count(&[idle]), 0);
    }

    /// The desktop of one of your other machines is a Space while it is
    /// there to open: shown and counted when it runs. A machine with no
    /// desktop to open (it only provides Spaces, is off, or has not
    /// answered) and This machine are not.
    #[test]
    fn a_shared_desktop_is_a_space_and_a_machine_without_one_is_not() {
        use crate::host::this_machine_space;
        let machine = |id: &str, features: &[&str], reachable: bool| {
            let mut r = row();
            r.id = format!("relay:{id}");
            r.provider = "relay".into();
            r.features = features.iter().map(|f| f.to_string()).collect();
            r.reachable = reachable;
            row_to_space(&r, 0)
        };
        let shared = machine("wsl", &["desktop_stream", "host_spaces"], true);
        let spaces_only = machine("studio", &["host_spaces", "files"], true);
        let off = machine("old", &["desktop_stream"], false);
        // Answers, but has not said what it shares: no desktop to list.
        let silent = machine("mini", &[], true);
        for (space, want) in [
            (&shared, DesktopAvailability::Available),
            (&spaces_only, DesktopAvailability::NotShared),
            (&off, DesktopAvailability::Offline),
            (&silent, DesktopAvailability::Offline),
        ] {
            assert!(is_machine_desktop(space) && is_remote_desktop(space));
            assert_eq!(desktop_availability(space), want, "{}", space.id);
        }
        let this_mac = this_machine_space(None, 0, SpaceOs::Macos);
        assert!(is_machine_desktop(&this_mac) && !is_remote_desktop(&this_mac));
        let ids = |v: Vec<Space>| v.into_iter().map(|s| s.id).collect::<Vec<_>>();
        let all = vec![
            this_mac,
            shared.clone(),
            spaces_only.clone(),
            off.clone(),
            silent.clone(),
        ];
        assert_eq!(
            ids(openable_spaces(&all)),
            ["relay:wsl"],
            "only the desktops there to open"
        );
        // A running one counts like a Space; the off one, the one that
        // keeps its desktop to itself and the silent one do not.
        assert_eq!(openable_count(&all), 1);
        assert_eq!(on_count(&all), 1);
        assert_eq!(on_count(&[off, spaces_only]), 0);
        // A Space a machine provides is a Space either way.
        let mut provided = row();
        provided.id = "relay:wsl/dev".into();
        provided.provider = "relay".into();
        provided.host = Some("wsl".into());
        let provided = row_to_space(&provided, 0);
        assert!(!is_remote_desktop(&provided));
        assert_eq!(ids(openable_spaces(&[provided])), ["relay:wsl/dev"]);
    }

    /// The notch and the menu bar count the Spaces on or starting, never a
    /// stopped one or This machine; the tiles still list the stopped ones.
    #[test]
    fn the_count_is_the_spaces_on_or_starting() {
        use crate::host::{HostSummaryInput, this_machine_space};
        let hosting = HostSummaryInput {
            configured: true,
            service_running: true,
            sharing: true,
            ..Default::default()
        };
        let this_mac = this_machine_space(Some(&hosting), 0, SpaceOs::Macos);
        let mut stopped = row();
        stopped.id = "local:a".into();
        stopped.provider = "local".into();
        stopped.reachable = false;
        stopped.power = Some("stop".into());
        stopped.power_state = Some("stopped".into());
        let mut running = stopped.clone();
        running.id = "local:b".into();
        running.reachable = true;
        running.power_state = Some("running".into());
        let mut out = vec![this_mac.clone()];
        for (i, r) in [&stopped, &stopped, &stopped, &stopped].iter().enumerate() {
            let mut s = row_to_space(r, 0);
            s.id = format!("local:s{i}");
            out.push(s);
        }
        assert!(!is_on(&this_mac));
        assert_eq!(openable_count(&out), 4);
        assert_eq!(on_count(&out), 0);
        assert_eq!(on_status_line(on_count(&out)), "No Spaces running");
        // Turning one on counts it at once.
        out[1].power.as_mut().unwrap().turning_on = Some(true);
        assert_eq!(on_count(&out), 1);
        assert_eq!(on_status_line(1), "1 Space running");
        // A running one counts; turning off counts until it is off.
        out.push(row_to_space(&running, 0));
        assert_eq!(on_count(&out), 2);
        out[2].status = SpaceStatus::Running;
        out[2].power.as_mut().unwrap().turning_on = Some(false);
        assert_eq!(on_count(&out), 3);
        assert_eq!(on_status_line(3), "3 Spaces running");
    }
}
