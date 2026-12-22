// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Facts an adapter reports to the shared policy, each one known or
//! unknown with the reason it could not be observed.

use std::time::Duration;

use anyhow::{ensure, Result};
use zbus::zvariant::OwnedObjectPath;

/// Browser renderers may discard a synthetic input event even when
/// their accessibility bridge reports success. Inspect this process family
/// once per decision, including single-process embedders.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Embedder {
    Chromium,
    WebKit,
    Other,
}

impl Embedder {
    pub(crate) fn observe(pid: u32) -> Self {
        let mut observed = Self::Other;
        for member in crate::proc_fs::process_family(pid) {
            let Ok(raw) = std::fs::read(format!("/proc/{member}/cmdline")) else {
                continue;
            };
            if crate::at_point_policy::cmdline_is_chromium_helper(&raw) {
                return Self::Chromium;
            }
            let command = String::from_utf8_lossy(&raw);
            if command.contains("WebKitWebProcess") || command.contains("WebKitNetworkProcess") {
                observed = Self::WebKit;
            }
        }
        observed
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Toolkit {
    pub gtk: bool,
    pub qt: bool,
    pub qt5: bool,
    vcl: bool,
}

impl Toolkit {
    pub(crate) fn observe(pid: u32) -> Self {
        crate::proc_fs::libraries(pid)
            .as_deref()
            .map(Self::from_maps)
            .unwrap_or_default()
    }
    pub(crate) fn from_maps(maps: &str) -> Self {
        Self {
            gtk: maps.contains("libgtk-3.so") || maps.contains("libgtk-4.so"),
            qt: maps.contains("libQt5Gui") || maps.contains("libQt6Gui"),
            qt5: maps.contains("libQt5Gui") || maps.contains("libQt5Widgets"),
            vcl: maps.contains("libvcl") || maps.contains("libmergedlo"),
        }
    }

    /// These toolkits discard synthetic XSendEvent pointer events.
    /// Qt still accepts plain keys, but shortcuts require an active window.
    pub(crate) fn drops_synthetic_pointer(self) -> bool {
        self.gtk || self.qt || self.vcl
    }
}

/// A fact an adapter observed, or why it could not.
pub enum Fact<T> {
    Known(T),
    Unknown(String),
}

/// The facts the policy admits an operation on.
pub struct Facts {
    pub locked: Fact<bool>,
    /// Whether the target's exact focus was read back right before dispatch.
    pub focused: Fact<bool>,
}

const LOCK_PROBE_CAP: Duration = Duration::from_millis(250);

/// Whether the session's screensaver reports itself active. KWin and X11
/// sessions ask `org.freedesktop.ScreenSaver`, GNOME asks
/// `org.gnome.ScreenSaver`; the answer counts only when the service's owner
/// runs in this process's logind session. niri, Sway and Hyprland expose no
/// lock state, and a missing service, a timeout or another session's owner
/// leave it unknown.
pub fn locked() -> Fact<bool> {
    use crate::session::Compositor;
    if matches!(
        crate::session::current().native(),
        Some(Compositor::Hyprland | Compositor::Niri | Compositor::Sway)
    ) {
        return Fact::Unknown("this compositor reports no lock state".into());
    }
    let gnome = crate::session::native_is(Compositor::Mutter);
    let (service, path) = if gnome {
        ("org.gnome.ScreenSaver", "/org/gnome/ScreenSaver")
    } else {
        (
            "org.freedesktop.ScreenSaver",
            "/org/freedesktop/ScreenSaver",
        )
    };
    let wait = super::operation_deadline(LOCK_PROBE_CAP)
        .saturating_duration_since(std::time::Instant::now());
    let probe = std::thread::spawn(move || -> Result<bool> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        runtime.block_on(async {
            tokio::time::timeout(wait, screensaver_active(service, path))
                .await
                .map_err(|_| anyhow::anyhow!("{service} did not answer within {wait:?}"))?
        })
    });
    match probe.join() {
        Ok(Ok(active)) => Fact::Known(active),
        Ok(Err(error)) => Fact::Unknown(format!("{service}.GetActive: {error:#}")),
        Err(_) => Fact::Unknown(format!("{service}.GetActive probe panicked")),
    }
}

async fn screensaver_active(service: &str, path: &str) -> Result<bool> {
    let session = zbus::Connection::session().await?;
    let bus = zbus::Proxy::new(
        &session,
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
    )
    .await?;
    let owner: String = bus.call("GetNameOwner", &(service,)).await?;
    let owner_pid: u32 = bus
        .call("GetConnectionUnixProcessID", &(owner.as_str(),))
        .await?;
    let system = zbus::Connection::system().await?;
    let logind = zbus::Proxy::new(
        &system,
        "org.freedesktop.login1",
        "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager",
    )
    .await?;
    let theirs: OwnedObjectPath = logind.call("GetSessionByPID", &(owner_pid,)).await?;
    let ours: OwnedObjectPath = logind
        .call("GetSessionByPID", &(std::process::id(),))
        .await?;
    ensure!(
        theirs == ours,
        "its owner runs in logind session {}, not this process's {}",
        theirs.as_str(),
        ours.as_str()
    );
    let saver = zbus::Proxy::new(&session, owner.as_str(), path, service).await?;
    Ok(saver.call("GetActive", &()).await?)
}
