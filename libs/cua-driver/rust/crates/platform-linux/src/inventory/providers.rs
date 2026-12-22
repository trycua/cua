// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::*;
use crate::session::{Compositor, LinuxSession};
use crate::wayland::{
    self, hyprland, kwin_access, kwin_capture, kwin_helper, niri, shell_helper, sway_ipc,
    umbriel_ipc,
};
use std::sync::atomic::{AtomicU64, Ordering};

// A disappearing protocol is an enumeration failure for the same session.
// Forget recognition on a new generation (e.g. after entering a nest).
static PROTOCOL_GENERATION: AtomicU64 = AtomicU64::new(0);

pub(super) fn read(session: &LinuxSession, filter: Option<u32>) -> Result<Listing> {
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
                Some(Ok(windows)) => plain(Provider::KWin, windows),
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
                    .and_then(wayland::inject_geometry);
                if let Some(g) = geometry {
                    wayland::apply_inject_geometry(&mut info, g);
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
