// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Window ids are meaningful only in the session that issued them. Resolve on
//! demand, including the process start time. A title or application-name join
//! is useful for discovery but never grants permission to send or crop.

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

    /// A shared sender needs compositor focus on this exact live surface.
    /// X11 focus is never evidence for a native Wayland action.
    pub(crate) fn has_focus(&self) -> Result<bool> {
        use crate::wayland::{hyprland, kwin_gate, niri, shell_helper};
        let pid = self.require_exact()?.pid;
        let id = self.key.id;
        Ok(match self.provider {
            Provider::Mutter => {
                shell_helper::trusted_focus(crate::interaction::operation_deadline(
                    std::time::Duration::from_secs(1),
                ))? == Some((Some(pid), id))
            }
            Provider::KWin | Provider::KWinHelper => kwin_gate::active_window()? == Some(id),
            Provider::Hyprland => hyprland::target_is_active(id, Some(pid))?,
            Provider::Niri => niri::keyboard_focus()? == Some(id),
            Provider::Sway | Provider::Umbriel => self.focused == Some(true),
            _ => false,
        })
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
    let listing = read(&session, filter)?;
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

/// Never ask an X root for a Wayland desktop's focus. An unknown owner or
/// unsupported readback is different from positive evidence of no focus.
pub(crate) fn focused(
    deadline: std::time::Instant,
) -> Result<Option<cua_driver_core::desktop_state::Window>> {
    use crate::session::Compositor::*;
    use crate::wayland::{hyprland, kwin_gate, niri, shell_helper, sway_ipc, umbriel_ipc};
    let session = session::current();
    ensure!(session.unproven().is_none(), "unattested desktop");
    let pair = match session.native() {
        None => crate::x11::active_window()
            .map(|id| {
                let pid = crate::x11::window_pid(id).context("X11 focus owner unknown")?;
                Ok::<_, anyhow::Error>((pid, id))
            })
            .transpose()?,
        Some(Sway) => sway_ipc::focused(deadline)?,
        Some(Umbriel) => umbriel_ipc::focused(deadline)?,
        Some(Niri) => niri::focused()?,
        Some(Hyprland) => hyprland::focused()?,
        Some(Mutter) => shell_helper::trusted_focus(deadline)?
            .map(|(pid, id)| {
                pid.map(|pid| (pid, id))
                    .context("Shell focus owner unknown")
            })
            .transpose()?,
        Some(KWin) => kwin_gate::active_window()?
            .map(|id| {
                let record = resolve(WindowKey::current(id), None)?;
                Ok::<_, anyhow::Error>((record.require_exact()?.pid, id))
            })
            .transpose()?,
        Some(Injected | Generic) => bail!("compositor focus readback unavailable"),
    };
    ensure!(
        std::time::Instant::now() <= deadline
            && session.generation == session::current().generation,
        "focus readback expired"
    );
    Ok(pair.map(|(pid, id)| cua_driver_core::desktop_state::Window { pid, id }))
}

/// Retain X11's modal/transient rules. Native window identity can only
/// come from the selected provider, including XWayland surfaces it owns.
pub(crate) fn input_window(pid: u32, id: Option<u64>) -> Result<(u32, u64)> {
    let id = match id {
        Some(id) => id,
        None if pid == 0 => {
            let active = focused(crate::interaction::operation_deadline(
                std::time::Duration::from_millis(500),
            ))?
            .context("no focused window, provide pid and window_id")?;
            return Ok((active.pid, active.id));
        }
        None => default_window(pid).context("ambiguous_window: specify an exact window_id")?,
    };
    if pid != 0 {
        // An explicit token can still address AT-SPI when the compositor
        // has no placement. Real input must separately prove an exact key.
        return Ok((pid, id));
    }
    let window = resolve(WindowKey::current(id), None)?;
    Ok((window.require_exact()?.pid, id))
}

pub(crate) fn default_window(pid: u32) -> Option<u64> {
    if session::is_wayland() {
        return for_pid(pid).ok().map(|r| r.key.id);
    }
    let windows = infos(Some(pid)).ok()?;
    let ids: Vec<_> = windows.iter().map(|w| w.xid).collect();
    crate::x11::pick_pid_window(
        &windows,
        crate::x11::focused_window_among(&ids),
        crate::x11::transient_for,
        crate::x11::active_window(),
    )
}

#[cfg(test)]
pub(crate) use crate::wayland::kwin_capture::register_popup;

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
                Provider::Hyprland | Provider::KWin => r.xwayland == Some(false),
                Provider::Niri | Provider::Injected => true,
                Provider::Sway | Provider::Mutter | Provider::Umbriel => r.xwayland != Some(true),
                _ => false,
            }
    })
}

pub const XWAYLAND_NOTE:&str="XWayland lists X11 windows only. Native Wayland windows may be hidden. Set CUA_DRIVER_RS_ENABLE_WAYLAND=1 and restart the driver for native Wayland support.";

use crate::session::{Compositor, LinuxSession};
use crate::wayland::{
    self, hyprland, kwin_access, kwin_capture, kwin_helper, niri, shell_helper, sway_ipc,
    umbriel_ipc,
};
use std::sync::atomic::{AtomicU64, Ordering};

// A disappearing protocol is an enumeration failure for the same session.
// Forget recognition on a new generation (e.g. after entering a nest).
static PROTOCOL_GENERATION: AtomicU64 = AtomicU64::new(0);

fn read(session: &LinuxSession, filter: Option<u32>) -> Result<Listing> {
    let generation = session.generation;
    let record = |provider, info| WindowRecord::new(generation, provider, info);
    let plain = |provider, windows: Vec<WindowInfo>| {
        Listing::new(
            provider,
            windows
                .into_iter()
                .map(|info| record(provider, info))
                .collect(),
        )
    };
    let mut listing = match session.native() {
        None => plain(
            Provider::X11,
            crate::x11::list_windows_checked(filter)
                .context("X11 window enumeration unavailable")?,
        ),
        Some(Compositor::Sway) => {
            let windows = sway_ipc::list_windows_checked()
                .context("Sway IPC window enumeration unavailable")?
                .context("Sway control socket disappeared")?;
            let incomplete = windows.iter().any(|w| !w.visibility_known || w.pid == 0);
            let records = windows
                .into_iter()
                .map(|w| {
                    let mut r = record(
                        Provider::Sway,
                        WindowInfo {
                            xid: w.id,
                            pid: (w.pid != 0).then_some(w.pid),
                            app_name: w.app_id,
                            title: w.title,
                            is_on_screen: w.visible,
                            z_index: None,
                            x: w.x,
                            y: w.y,
                            width: w.width,
                            height: w.height,
                        },
                    );
                    r.focused = Some(w.focused);
                    r.content_offset = (w.content_x, w.content_y);
                    r.floating = w.floating;
                    r.xwayland = w.xwayland;
                    r
                })
                .collect();
            let mut listing = Listing::new(Provider::Sway, records);
            if incomplete {
                listing.partial_reason =
                    Some("Sway did not report every surface's owner and visibility");
            }
            listing
        }
        Some(Compositor::Hyprland) => {
            let windows =
                hyprland::list_windows().context("Hyprland window enumeration unavailable")?;
            let records = windows
                .into_iter()
                .map(|w| {
                    let mut r = record(
                        Provider::Hyprland,
                        WindowInfo {
                            xid: w.address,
                            pid: Some(w.pid),
                            app_name: w.app_id,
                            title: w.title,
                            is_on_screen: w.visible,
                            z_index: None,
                            x: w.x,
                            y: w.y,
                            width: w.width,
                            height: w.height,
                        },
                    );
                    r.floating = w.floating;
                    r.xwayland = w.xwayland;
                    r
                })
                .collect();
            Listing::new(Provider::Hyprland, records)
        }
        Some(Compositor::Niri) => {
            let windows = niri::list_windows().context("niri window enumeration unavailable")?;
            let records = windows
                .into_iter()
                .map(|w| {
                    let size = w.size;
                    let floating = w.floating;
                    let focused = w.focused;
                    let mut r = record(Provider::Niri, wayland::niri_window_info(w));
                    r.focused = Some(focused);
                    r.size = size.or(r.size);
                    r.floating = floating;
                    r
                })
                .collect();
            Listing::new(Provider::Niri, records)
        }
        Some(Compositor::Umbriel) => {
            let windows = umbriel_ipc::list_windows_result()
                .context("Umbriel window enumeration unavailable")?;
            let records = windows
                .into_iter()
                .map(|w| {
                    let mut r = record(
                        Provider::Umbriel,
                        WindowInfo {
                            xid: w.id,
                            pid: Some(w.pid),
                            app_name: w.app_id,
                            title: w.title,
                            is_on_screen: w.visible,
                            z_index: None,
                            x: w.x,
                            y: w.y,
                            width: w.width,
                            height: w.height,
                        },
                    );
                    r.focused = Some(w.focused);
                    r
                })
                .collect();
            Listing::new(Provider::Umbriel, records)
        }
        Some(Compositor::Mutter) => match shell_helper::list_windows_checked(filter)? {
            Some(windows) => plain(Provider::Mutter, windows),
            None => protocols(session, filter)?,
        },
        Some(Compositor::KWin) => {
            let workspace = kwin_access::allowed().then(kwin_capture::list_windows);
            match workspace {
                Some(Ok(windows)) => Listing::new(
                    Provider::KWin,
                    windows
                        .into_iter()
                        .map(|observed| {
                            let mut target = record(Provider::KWin, observed.info);
                            // A popup, XWayland client or unknown property is never a native proof.
                            target.xwayland = observed.native_wayland.then_some(false);
                            target
                        })
                        .collect(),
                ),
                result => match kwin_helper::list_window_infos_checked()? {
                    Some(windows) => plain(Provider::KWinHelper, windows),
                    None => {
                        if let Some(Err(error)) = result {
                            return Err(error.context("KWin window enumeration unavailable"));
                        }
                        protocols(session, filter)?
                    }
                },
            }
        }
        Some(Compositor::Generic | Compositor::Injected) => protocols(session, filter)?,
    };
    if let Some(pid) = filter {
        listing
            .windows
            .retain(|record| record.info.pid == Some(pid));
    }
    Ok(listing)
}

fn protocols(session: &LinuxSession, filter: Option<u32>) -> Result<Listing> {
    let generation = session.generation;
    let injected = session.native() == Some(Compositor::Injected);
    let mut native = wayland::protocol_inventory(injected)?;
    if native.is_some() {
        PROTOCOL_GENERATION.store(generation, Ordering::Release);
    } else if PROTOCOL_GENERATION.load(Ordering::Acquire) == generation {
        bail!("previously recognized Wayland window protocol disappeared");
    }
    let matches = native
        .as_ref()
        .is_some_and(|(_, windows)| windows.iter().any(|w| filter.is_none() || filter == w.pid));
    if !matches {
        // Only an unsupported protocol or a successful but incomplete
        // enumeration permits accessibility discovery. A crashed provider
        // must not be interpreted as a desktop with no credential prompt.
        let mut accessible = match crate::atspi::list_windows_checked(filter) {
            Ok(ws) => ws,
            Err(_) if native.is_some() => Vec::new(),
            Err(error) => {
                return Err(
                    error.context("Wayland protocols unavailable and AT-SPI enumeration failed")
                )
            }
        };
        if !accessible.is_empty() || native.is_none() {
            if !injected && session.endpoints.path("DISPLAY").is_some() {
                let mut clients = crate::x11::list_windows_checked(filter)
                    .context("XWayland window enumeration unavailable")?;
                let seen = clients.iter().filter_map(|w| w.pid).collect();
                wayland::merge_atspi_windows(&mut clients, &seen, accessible);
                accessible = clients;
            }
            native = Some((Provider::Accessibility, accessible));
        }
    }
    let (mut provider, windows) = native.context("Wayland inventory unavailable")?;
    let mut counts = std::collections::HashMap::new();
    if injected {
        provider = Provider::Injected;
        for pid in windows.iter().filter_map(|w| w.pid) {
            *counts.entry(pid).or_insert(0_usize) += 1;
        }
    }
    let records = windows
        .into_iter()
        .map(|mut info| {
            if injected {
                // g <pid> succeeds only for the compositor's unique mapped
                // client. Do not stamp every AT-SPI sibling with that origin.
                let geometry = info
                    .pid
                    .filter(|pid| counts.get(pid) == Some(&1))
                    .and_then(wayland::cua_compositor::geometry);
                if let Some(g) = geometry {
                    wayland::cua_compositor::apply_geometry(&mut info, g);
                    let mut record = WindowRecord::new(generation, provider, info);
                    record.content_offset = (
                        g.accessibility_offset.0.saturating_sub(g.origin.0),
                        g.accessibility_offset.1.saturating_sub(g.origin.1),
                    );
                    return record;
                }
                let mut record = WindowRecord::new(generation, provider, info);
                record.identity = Identity::Heuristic("ambiguous_injected_client");
                record.placement = None;
                return record;
            }
            WindowRecord::new(generation, provider, info)
        })
        .collect();
    Ok(Listing::new(provider, records))
}

pub(crate) mod manage {
    //! A single target-specific mutation, followed by live observation. No
    //! command accepts an implicit focused window. Never retry a timed-out write.

    use super::{Placement, Provider, WindowRecord};
    use crate::interaction::{confirm, operation_deadline};
    use crate::wayland::{hyprland, niri, shell_helper, sway_ipc};
    use anyhow::{ensure, Result};
    use cua_driver_core::action_record::ActionTransport;
    use std::time::{Duration, Instant};

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(crate) enum WindowManageRoute {
        X11,
        WinRects,
        Sway,
        Hyprland,
        Niri,
    }

    #[derive(Debug)]
    pub(crate) struct Unsupported(pub &'static str);
    impl std::fmt::Display for Unsupported {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "unsupported_operation: {}", self.0)
        }
    }
    impl std::error::Error for Unsupported {}

    pub(crate) struct Mutation {
        pub transport: ActionTransport,
        pub observed: Option<Placement>,
        pub changed: bool,
        pub confirmed: bool,
        pub error: Option<String>,
    }

    impl WindowManageRoute {
        pub(crate) fn for_provider(provider: Provider) -> Result<Self, Unsupported> {
            match provider {
                Provider::X11 => Ok(Self::X11),
                Provider::Mutter => Ok(Self::WinRects),
                Provider::Sway => Ok(Self::Sway),
                Provider::Hyprland => Ok(Self::Hyprland),
                Provider::Niri => Ok(Self::Niri),
                _ => Err(Unsupported(
                    "this compositor cannot set an exact window frame",
                )),
            }
        }

        fn check(self, before: Placement, requested: Placement, floating: bool) -> Result<()> {
            use WindowManageRoute::*;
            if self == X11 {
                return Ok(());
            }
            ensure!(
                crate::layout::valid_dimensions(requested.width, requested.height),
                "requested dimensions are out of range"
            );
            match self {
                WinRects
                    if (before.width, before.height) != (requested.width, requested.height) =>
                {
                    Err(
                        Unsupported("WinRects can move a window only when its size is unchanged")
                            .into(),
                    )
                }
                Sway | Hyprland | Niri if !floating => Err(Unsupported(
                    "only confirmed floating windows can be moved or resized",
                )
                .into()),
                _ => Ok(()),
            }
        }

        fn transport(self) -> ActionTransport {
            match self {
                Self::X11 => ActionTransport::LinuxX11ConfigureWindow,
                Self::WinRects => ActionTransport::LinuxGnomeShell,
                Self::Sway => ActionTransport::LinuxSwayIpc,
                Self::Hyprland => ActionTransport::LinuxHyprlandIpc,
                Self::Niri => ActionTransport::LinuxNiriIpc,
            }
        }
    }

    pub(crate) fn set_frame(pid: u32, id: u64, requested: Placement) -> Result<Mutation> {
        let target = super::resolve(super::WindowKey::current(id), Some(pid))?;
        let route = WindowManageRoute::for_provider(target.provider)?;
        target.require_exact()?;
        let before = target
            .placement
            .ok_or(Unsupported("an exact starting frame is unavailable"))?;
        route.check(before, requested, target.floating)?;
        let transport = route.transport();
        if route == WindowManageRoute::X11 {
            let (x, y, w, h) = requested.tuple();
            let (observed, confirmed, error) = crate::x11::set_window_frame(id, pid, x, y, w, h)?;
            let observed = observed.map(|w| Placement {
                x: w.x,
                y: w.y,
                width: w.width,
                height: w.height,
            });
            return Ok(Mutation {
                transport,
                observed,
                changed: observed.is_some_and(|r| before != r),
                confirmed,
                error,
            });
        }
        crate::session::runtime().admit_input()?;
        let deadline = operation_deadline(Duration::from_millis(1600));
        if route == WindowManageRoute::Niri {
            niri::validate_move(&target, requested)?;
        }
        if route == WindowManageRoute::WinRects {
            ensure!(
                shell_helper::can_move(deadline),
                Unsupported("WinRects API 13 or newer is required to move this window")
            );
        }
        let applied = if before == requested {
            Ok(())
        } else {
            send(route, &target, before, requested, deadline)
        };
        let mut error = applied.err().map(|e| e.to_string());
        let mut observed = None;
        let readback = confirm(deadline, |_| -> Result<bool> {
            observed = target.refresh()?.placement;
            Ok(observed == Some(requested) || error.is_some())
        });
        let confirmed = matches!(readback, Ok(true)) && observed == Some(requested);
        if let Err(readback) = readback {
            error.get_or_insert_with(|| readback.to_string());
        }
        Ok(Mutation {
            transport,
            observed,
            changed: observed.is_some_and(|r| before != r),
            confirmed,
            error,
        })
    }

    fn send(
        route: WindowManageRoute,
        target: &WindowRecord,
        before: Placement,
        frame: Placement,
        deadline: Instant,
    ) -> Result<()> {
        let id = target.key.id;
        ensure!(
            Instant::now() < deadline,
            "set_window_frame timed out before dispatch"
        );
        match route {
            WindowManageRoute::X11 => unreachable!(),
            WindowManageRoute::WinRects => {
                shell_helper::move_window(id, frame.x, frame.y, deadline)
            }
            WindowManageRoute::Sway => sway_ipc::set_frame(id, before, frame, deadline),
            WindowManageRoute::Hyprland => hyprland::set_frame(target, before, frame, deadline),
            WindowManageRoute::Niri => niri::set_frame(target, before, frame, deadline),
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        #[test]
        fn unsupported_or_tiled_requests_are_rejected_in_full_before_dispatch() {
            let old = Placement {
                x: -104,
                y: 83,
                width: 501,
                height: 409,
            };
            let moved = Placement { x: -7, ..old };
            let resized = Placement {
                height: 402,
                ..moved
            };
            for route in [
                WindowManageRoute::Sway,
                WindowManageRoute::Niri,
                WindowManageRoute::Hyprland,
            ] {
                assert!(route
                    .check(old, moved, false)
                    .unwrap_err()
                    .is::<Unsupported>());
                assert!(route.check(old, resized, true).is_ok());
            }
            assert!(WindowManageRoute::WinRects.check(old, moved, false).is_ok());
            assert!(WindowManageRoute::WinRects
                .check(old, resized, true)
                .unwrap_err()
                .is::<Unsupported>());
            for provider in [
                Provider::KWin,
                Provider::KWinHelper,
                Provider::Injected,
                Provider::Umbriel,
                Provider::Wlr,
                Provider::Ext,
                Provider::Accessibility,
            ] {
                assert!(WindowManageRoute::for_provider(provider).is_err());
            }
        }
    }
}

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
    fn passive_popups_are_not_pid_defaults_even_with_the_highest_stacking_position() {
        let popup = register_popup("pid-read-popup", "main");
        let mut menu = record(popup, 0);
        menu.info.z_index = Some(9);
        let listing = Listing::new(Provider::KWin, vec![menu, record(1, 0)]);
        assert_eq!(listing.for_pid(std::process::id()).unwrap().key.id, 1);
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
