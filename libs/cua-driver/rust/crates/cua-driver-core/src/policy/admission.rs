// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Apply the same identities to direct requests, normalized wire targets,
//! batch steps, and discovery. No caller-supplied name can clear a native PID.

use super::{excluded_target, Exclusions};
use crate::{
    driver::{Body, Command, Outcome},
    engine::NativeCommand,
    os::{Os, Refusal, RefusalCode, WindowRecord},
    screen_lock::LockScope,
    CaptureFilter,
};
use std::sync::Arc;

impl Exclusions {
    /// Check an explicit recipient before the resolver can enumerate or
    /// describe a protected app. Check the resolved command again at dispatch.
    pub(crate) fn admit_recipient<B: Os>(
        &self,
        os: &B,
        pid: Option<u32>,
        window: Option<u64>,
    ) -> Result<(), Refusal> {
        if pid.is_some_and(|pid| self.filter.excludes_target(os, pid, window)) {
            return Err(excluded_target());
        }
        if let Some(id) = window {
            let owner = os
                .window_owner(id)
                .filter(|&p| p != 0)
                .ok_or_else(excluded_target)?;
            if pid.is_some_and(|p| p != owner)
                || pid.is_none() && self.filter.excludes_target(os, owner, Some(id))
            {
                return Err(excluded_target());
            }
        }
        Ok(())
    }

    pub(crate) fn admit<B: Os>(&self, os: &B, command: &Command<B>) -> Result<(), Refusal> {
        self.verify()?;
        let filter = &self.filter;
        let args = command.arguments().json();
        let name = command.name.as_str();
        if ["bundle_id", "app", "name", "path", "launch_path", "aumid"]
            .iter()
            .any(|key| {
                args[*key]
                    .as_str()
                    .is_some_and(|value| filter.excludes_id(value))
            })
        {
            return Err(excluded_target());
        }
        let pid = command.resolved_pid();
        let window = command.window();
        self.admit_recipient(os, pid, window)?;
        for &id in &command.target.drag_windows {
            self.admit_recipient(os, pid, Some(id))?;
        }
        // A desktop coordinate or the current keyboard focus is not a stable
        // recipient. Require a native target when enforcing app exclusions.
        if crate::lanes::is_physical_desktop_action(name)
            && (command.target.scope == LockScope::DesktopInput
                || pid.is_none() && window.is_none() && command.target.drag_windows.is_empty())
        {
            return Err(excluded_target());
        }
        // These paths can obtain arbitrary desktop pixels or operate on an
        // unauthenticated process. Do not let them bypass the filtered reader.
        if name == "start_recording"
            || args.get("debug_image_out").is_some()
            || matches!(
                name,
                "browser_cdp" | "get_browser_state" | "browser_prepare"
            ) && pid.is_none()
            || matches!(command.body, Body::Host(..))
                && matches!(
                    name,
                    "get_desktop_state"
                        | "get_window_state"
                        | "active_context"
                        | "browser_window_tabs"
                        | "select_browser_tab"
                        | "list_windows"
                        | "list_apps"
                )
        {
            return Err(Refusal::new(
                RefusalCode::PermissionDenied,
                "This operation cannot guarantee application exclusion.",
            )
            .reason("exclusion_unavailable"));
        }
        Ok(())
    }

    pub(crate) fn bind<B: Os>(self: &Arc<Self>, command: &mut Command<B>) {
        match &mut command.body {
            Body::Native(NativeCommand::Desktop(read)) => read.access.narrow(self),
            Body::Native(NativeCommand::Window(read)) => read.access.narrow(self),
            _ => {}
        }
    }

    pub(crate) fn filter_inventory<B: Os>(
        &self,
        os: &B,
        outcome: &mut Outcome,
    ) -> Result<(), Refusal> {
        let visible = |w: &WindowRecord| self.filter.visible_record(os, w);
        match outcome {
            Outcome::Windows(list) => {
                self.verify()?;
                list.windows.retain(visible);
                crate::engine::windows::dense_z(&mut list.windows);
            }
            Outcome::Apps(apps) => {
                self.verify()?;
                self.filter_apps(os, apps);
            }
            _ => {}
        }
        Ok(())
    }

    pub(crate) fn filter_apps<B: Os>(&self, os: &B, apps: &mut crate::os::AppList) {
        apps.retain_mut(|(app, windows)| {
            if let Some(windows) = windows {
                windows.retain(|w| self.filter.visible_record(os, w));
            }
            !self.filter.excludes(
                Some(app.pid),
                app.bundle_id.iter().chain([&app.name]).map(String::as_str),
            ) && (!app.running || !self.filter.excludes_target(os, app.pid, None))
        });
    }
}

impl CaptureFilter {
    pub(crate) fn visible_record<B: Os>(&self, os: &B, window: &WindowRecord) -> bool {
        window
            .pid
            .is_some_and(|pid| !self.excludes_target(os, pid.0, Some(window.id.0)))
            && !self.excludes_id(&window.app)
    }
}

// Process stems also match .exe. Dotted descendants cover helpers, browser
// bridges, and launchers without matching an unrelated sibling prefix.
pub(super) const SENSITIVE: &[&str] = &[
    "1password",
    "onepassword",
    "com.1password",
    "com.onepassword.onepassword",
    "com.agilebits",
    "2bua8c4s2c.com.agilebits",
    "2bua8c4s2c.com.1password",
    "keychain access",
    "keychainaccess",
    "com.apple.keychainaccess",
    "com.apple.passwords",
    "passwords",
    "bitwarden",
    "com.bitwarden.desktop",
    "com.bitwarden.mac",
    "dashlane",
    "com.dashlane.dashlanephonefinal",
    "com.dashlane.dashlane",
    "nordpass",
    "com.nordsec.nordpass",
    "com.nordpass.macos.nordpass",
    "com.nordpass.nordpass",
    "proton pass",
    "proton-pass",
    "protonpass",
    "me.proton.pass",
    "ch.protonmail.pass",
    "lastpass",
    "com.lastpass.lastpass",
    "com.lastpass.lastpassmacdesktop",
    "keepassxc",
    "org.keepassxc.keepassxc",
    "org.keepassx.keepassxc",
    "keepassx",
    "org.keepassx.keepassx",
    "onekeepass",
    "com.onekeepass.onekeepass",
    "keepass",
    "keepass2",
    "macpass",
    "com.hicknhacksoftware.macpass",
    "keeweb",
    "net.antelle.keeweb",
    "strongbox",
    "com.markmcguill.strongbox",
    "enpass",
    "in.sinew.enpass",
    "in.sinew.enpass-desktop",
    "keeper",
    "keeperpasswordmanager",
    "com.keepersecurity.passwordmanager",
    "com.callpod.keepermac",
    "roboform",
    "com.sibersystems.roboform",
    "com.sibersystems.roboformmac",
    "stickypassword",
    "stpass",
    "buttercup",
    "buttercup-desktop",
    "pw.buttercup.desktop",
    "elpass",
    "app.elpass.macos",
    "authpass",
    "app.authpass.authpass",
    "pwsafe",
    "org.pwsafe.pwsafe",
    "seahorse",
    "org.gnome.seahorse",
    "secrets",
    "com.outercorner.secrets",
    "com.outercorner.secrets4",
    "org.gnome.world.secrets",
    "org.gnome.passwordsafe",
    "app.drey.keyrack",
    "keyrack",
    "kwalletmanager5",
    "org.kde.kwalletmanager5",
    "kwalletmanager",
    "org.kde.kwalletmanager",
    "kwalletd5",
    "kwalletd6",
    "ksecretd",
    "keepsecret",
    "org.kde.keepsecret",
    "com.trycua.live",
    "cua-live",
    "cua live",
    "securityagent",
    "com.apple.securityagent",
    "com.apple.coreservicesuiagent",
    "com.apple.usernotificationcenter",
    "com.apple.localauthentication.uihost",
    "com.apple.localauthentication.uiagent",
    "com.apple.coreauthui",
    "com.apple.security.authorizationhost",
    "consent.exe",
    "credentialuibroker.exe",
    "lockapp.exe",
    "logonui.exe",
    "securityhealthhost.exe",
    "polkit-gnome-authentication-agent-1",
    "polkit-kde-authentication-agent-1",
    "gcr-prompter",
    "pinentry",
    "pinentry-gnome3",
    "pinentry-qt",
    "pinentry-gtk-2",
];
