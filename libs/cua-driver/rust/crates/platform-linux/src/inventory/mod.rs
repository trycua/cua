// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Window ids are meaningful only in the session that issued them. Resolve on
//! demand, including the process start time. A title or application-name join
//! is useful for discovery but never grants permission to send or crop.

pub(crate) mod manage;
mod providers;
use crate::session::{self, Backend, ProcessInstance};
use crate::x11::WindowInfo;
use anyhow::{bail, ensure, Context, Result};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct WindowKey {
    pub generation: u64,
    pub id: u64,
}

impl WindowKey {
    pub fn current(id: u64) -> Self {
        Self {
            generation: session::current().generation,
            id,
        }
    }
}

#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub enum Provider {
    X11,
    Sway,
    Hyprland,
    Niri,
    Umbriel,
    KWin,
    KWinHelper,
    Mutter,
    Injected,
    Ext,
    Wlr,
    Accessibility,
}

impl Provider {
    pub fn name(self) -> &'static str {
        match self {
            Self::X11 => "x11",
            Self::Sway => "sway",
            Self::Niri => "niri",
            Self::Hyprland => "hyprland",
            Self::Umbriel => "umbriel",
            Self::KWin => "kwin",
            Self::KWinHelper => "kwin_helper",
            Self::Mutter => "winrects",
            Self::Injected => "cua_compositor",
            Self::Ext => "ext_foreign_toplevel",
            Self::Wlr => "wlr_foreign_toplevel",
            Self::Accessibility => "at_spi",
        }
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum Identity {
    Exact,
    Heuristic(&'static str),
}

#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub struct Placement {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl Placement {
    pub fn tuple(self) -> (i32, i32, u32, u32) {
        (self.x, self.y, self.width, self.height)
    }
}

#[derive(Clone, Debug)]
pub struct WindowRecord {
    pub key: WindowKey,
    pub owner: Option<ProcessInstance>,
    pub provider: Provider,
    pub identity: Identity,
    pub placement: Option<Placement>,
    /// niri can report a content size even when it cannot place a tile.
    pub size: Option<(u32, u32)>,
    pub content_offset: (i32, i32),
    pub focused: Option<bool>,
    /// True only for a confirmed floating window outside fullscreen.
    pub floating: bool,
    pub xwayland: Option<bool>,
    pub info: WindowInfo,
}

/// The invariants shared by window-local accessibility extents and pixels.
/// Placement can change without changing a local coordinate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WindowBasis {
    pub key: WindowKey,
    pub owner: ProcessInstance,
    pub size: (u32, u32),
    pub content_offset: (i32, i32),
    pub provider: Provider,
}
impl WindowRecord {
    pub(crate) fn basis(&self) -> Option<WindowBasis> {
        if !self.exact() {
            return None;
        }
        Some(WindowBasis {
            key: self.key,
            owner: self.owner?,
            size: self.size?,
            content_offset: self.content_offset,
            provider: self.provider,
        })
    }

    pub(super) fn new(generation: u64, provider: Provider, info: WindowInfo) -> Self {
        let owner = info.pid.and_then(ProcessInstance::read);
        let key = WindowKey {
            generation,
            id: info.xid,
        };
        let identity = match provider {
            Provider::Wlr => Identity::Heuristic("connection_local_handle"),
            Provider::Accessibility => Identity::Heuristic("accessibility_only"),
            // The ext identifier names the surface. Its PID is a toolkit
            // correlation and is not a compositor-backed focus capability.
            Provider::Ext => Identity::Heuristic("owner_not_attested"),
            _ if owner.is_none() => Identity::Heuristic("owner_unavailable"),
            _ => Identity::Exact,
        };
        let size = (info.width > 0 && info.height > 0).then_some((info.width, info.height));
        let placement = (identity == Identity::Exact && size.is_some()).then_some(Placement {
            x: info.x,
            y: info.y,
            width: info.width,
            height: info.height,
        });
        Self {
            key,
            provider,
            identity,
            owner,
            placement,
            size,
            content_offset: (0, 0),
            focused: None,
            floating: false,
            xwayland: None,
            info,
        }
    }

    pub fn exact(&self) -> bool {
        self.identity == Identity::Exact && self.owner.is_some()
    }

    pub fn geometry_status(&self) -> &'static str {
        match (&self.identity, self.placement, self.size) {
            (Identity::Exact, Some(_), _) => "exact",
            _ => "unavailable",
        }
    }

    pub fn require_exact(&self) -> Result<ProcessInstance> {
        ensure!(
            self.key.generation == session::current().generation,
            "window_identity_stale: desktop session changed"
        );
        if let Identity::Heuristic(reason) = self.identity {
            bail!(
                "surface_identity_unproven: window {} has no exact owner ({reason})",
                self.key.id
            );
        }
        self.owner
            .filter(|o| o.alive())
            .context("window_identity_stale: window owner exited")
    }

    /// A fresh observation must name the same owner and the same native
    /// handle. A prior successful list is never sufficient.
    pub fn refresh(&self) -> Result<Self> {
        let owner = self.require_exact()?;
        let current = resolve(self.key, Some(owner.pid))?;
        ensure!(
            current.require_exact()? == owner && current.provider == self.provider,
            "window_identity_stale: window owner changed"
        );
        Ok(current)
    }
}

pub struct Listing {
    pub windows: Vec<WindowRecord>,
    pub provider: Provider,
    pub partial_reason: Option<&'static str>,
}

/// Keep the placement verdict alongside the public record while the tools
/// filter, rerank or rebase it. An unplaced 0,0 is never a usable target.
pub(crate) struct GeometryReport(std::collections::HashMap<u64, &'static str>);

impl GeometryReport {
    pub fn describe(&self, window: &WindowInfo, mut value: serde_json::Value) -> serde_json::Value {
        value["geometry_status"] = self
            .0
            .get(&window.xid)
            .copied()
            .unwrap_or("unavailable")
            .into();
        value
    }
}

impl Listing {
    pub(crate) fn into_report(self) -> (Vec<WindowInfo>, GeometryReport) {
        let placement = GeometryReport(
            self.windows
                .iter()
                .map(|r| (r.key.id, r.geometry_status()))
                .collect(),
        );
        (self.into_infos(), placement)
    }

    fn new(provider: Provider, windows: Vec<WindowRecord>) -> Self {
        let partial_reason = match provider {
            Provider::X11 if session::backend() == Backend::XWayland => Some("xwayland_only"),
            Provider::Accessibility => Some("accessibility_only"),
            Provider::Wlr | Provider::Ext => Some("owner_not_attested"),
            _ => None,
        };
        Self {
            windows,
            provider,
            partial_reason,
        }
    }

    pub fn status(&self) -> cua_driver_contract::InventoryStatus {
        cua_driver_contract::InventoryStatus {
            provider: self.provider.name().into(),
            completeness: if self.partial_reason.is_some() {
                "partial"
            } else {
                "complete"
            }
            .into(),
            reason: self.partial_reason.map(str::to_owned),
        }
    }

    pub fn into_infos(self) -> Vec<WindowInfo> {
        self.windows.into_iter().map(|r| r.info).collect()
    }

    fn find(self, key: WindowKey, pid: Option<u32>) -> Result<WindowRecord> {
        let mut candidates = self.windows.into_iter().filter(|r| r.key == key);
        let first = candidates
            .next()
            .context("window_identity_stale: window is no longer listed")?;
        ensure!(
            candidates.next().is_none(),
            "surface_identity_unproven: duplicate window id"
        );
        ensure!(
            pid.is_none() || first.info.pid == pid,
            "window_identity_stale: pid does not own this window"
        );
        Ok(first)
    }

    /// Focus can disambiguate two siblings. List order, area and focus
    /// recency cannot. Passive popups never receive the keyboard.
    pub fn for_pid(&self, pid: u32) -> Option<&WindowRecord> {
        let mut eligible = self.windows.iter().filter(|w| {
            w.exact() && w.info.pid == Some(pid) && w.info.is_on_screen && !is_popup(w.key.id)
        });
        let first = eligible.next()?;
        let Some(second) = eligible.next() else {
            return Some(first);
        };
        let mut focused = [first, second]
            .into_iter()
            .chain(eligible)
            .filter(|w| w.focused == Some(true));
        let candidate = focused.next()?;
        focused.next().is_none().then_some(candidate)
    }
}

pub fn list(filter: Option<u32>) -> Result<Listing> {
    let session = session::current();
    let listing = providers::read(&session, filter)?;
    ensure!(
        session.generation == session::current().generation,
        "window_identity_stale: session changed while listing windows"
    );
    Ok(listing)
}

pub fn infos(filter: Option<u32>) -> Result<Vec<WindowInfo>> {
    Ok(list(filter)?.into_infos())
}

pub fn resolve(key: WindowKey, pid: Option<u32>) -> Result<WindowRecord> {
    ensure!(
        key.id != 0 && key.generation == session::current().generation,
        "window_identity_stale: invalid id or generation"
    );
    if !session::is_wayland() {
        // Include override-redirect popups, which the WM client list omits.
        let info = crate::x11::window_info(key.id)
            .context("window_identity_stale: X11 window unavailable")?;
        ensure!(
            pid.is_none() || info.pid == pid,
            "window_identity_stale: X11 owner changed"
        );
        return Ok(WindowRecord::new(key.generation, Provider::X11, info));
    }
    list(pid)?.find(key, pid)
}

pub(crate) fn exact(pid: u32, id: u64) -> Result<WindowRecord> {
    let record = resolve(WindowKey::current(id), Some(pid))?;
    record.require_exact()?;
    Ok(record)
}

pub(crate) fn for_pid(pid: u32) -> Result<WindowRecord> {
    let listing = list(Some(pid))?;
    listing
        .for_pid(pid)
        .cloned()
        .context("ambiguous_window: specify an exact window_id for this pid")
}

pub(crate) fn is_popup(id: u64) -> bool {
    crate::wayland::kwin_capture::popup_owner(id).is_some()
}

pub(crate) fn is_kwin(id: u64) -> bool {
    crate::wayland::kwin_capture::listed(id)
}

pub(crate) fn origin(pid: u32, id: u64) -> Option<(i32, i32)> {
    let record = if id == 0 {
        for_pid(pid)
    } else {
        exact(pid, id)
    }
    .ok()?;
    let rect = record.placement?;
    if record.provider == Provider::Injected {
        return Some((
            rect.x.checked_add(record.content_offset.0)?,
            rect.y.checked_add(record.content_offset.1)?,
        ));
    }
    Some((rect.x, rect.y))
}

/// Only the Shell which attested these ids can prove GNOME membership.
/// Do not substitute AT-SPI discovery if WinRects disappears during a walk.
pub(crate) fn shell_ids(pid: u32) -> Option<Vec<u64>> {
    if !session::native_is(session::Compositor::Mutter) {
        return None;
    }
    crate::wayland::shell_helper::trusted_window_ids_for_pid(pid)
}

pub(crate) fn native_origin_attested(pid: u32, id: u64) -> bool {
    if !session::is_wayland() || id == 0 {
        return false;
    }
    exact(pid, id).is_ok_and(|r| {
        r.placement.is_some()
            && match r.provider {
                Provider::Hyprland => r.xwayland == Some(false),
                Provider::Niri | Provider::Injected => true,
                Provider::Sway
                | Provider::KWin
                | Provider::KWinHelper
                | Provider::Mutter
                | Provider::Umbriel => r.xwayland != Some(true),
                _ => false,
            }
    })
}

pub const XWAYLAND_NOTE:&str="XWayland lists X11 windows only. Native Wayland windows may be hidden. Set CUA_DRIVER_RS_ENABLE_WAYLAND=1 and restart the driver for native Wayland support.";

#[cfg(test)]
mod tests {
    use super::*;
    fn record(id: u64, x: i32) -> WindowRecord {
        WindowRecord::new(
            session::current().generation,
            Provider::Sway,
            WindowInfo {
                xid: id,
                pid: Some(std::process::id()),
                title: "same title".into(),
                app_name: "same app".into(),
                is_on_screen: true,
                x,
                y: 0,
                width: 640,
                height: 480,
                z_index: None,
            },
        )
    }

    #[test]
    fn same_pid_siblings_are_not_interchangeable_even_if_their_titles_match() {
        let pid = std::process::id();
        let mut windows = vec![record(1, -640), record(2, 0)];
        let first = windows[0].key;
        let mut listing = Listing::new(Provider::Sway, windows.clone());
        assert!(listing.for_pid(pid).is_none());
        listing.windows[1].focused = Some(true);
        assert_eq!(listing.for_pid(pid).unwrap().key.id, 2);
        assert_eq!(
            listing.find(first, Some(pid)).unwrap().placement.unwrap().x,
            -640
        );
        windows.remove(0);
        assert!(Listing::new(Provider::Sway, windows)
            .find(first, Some(pid))
            .is_err());
    }

    #[test]
    fn ambiguous_recycled_and_cross_generation_handles_are_not_proof() {
        let r = record(12, 0);
        assert!(Listing::new(Provider::Sway, vec![r.clone(), r.clone()])
            .find(r.key, None)
            .is_err());
        assert!(Listing::new(Provider::Sway, vec![r.clone()])
            .find(
                WindowKey {
                    generation: r.key.generation + 1,
                    ..r.key
                },
                None
            )
            .is_err());
        assert!(Listing::new(Provider::Sway, vec![r.clone()])
            .find(r.key, Some(1))
            .is_err());
        let mut stale = r.clone();
        stale.owner.as_mut().unwrap().start_time += 1;
        assert!(stale.require_exact().is_err());
        let guessed = WindowRecord::new(r.key.generation, Provider::Wlr, r.info);
        assert!(guessed.placement.is_none());
        assert!(guessed.require_exact().is_err());
    }
}
