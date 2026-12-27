// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Whether KWin lets this executable list and capture windows: the
//! `kwin-capture` switch, a saved portal Deny, and the desktop entry that KWin
//! 6.7 and older require.

use super::{canonical, Probe};
use platform_linux::desktop::{Compositor, Desktop};
use platform_linux::kwin_registration::requires_desktop_entry;
use platform_linux::wayland::kwin_access::{doctor_status, Entry, Setting, Status};
use serde_json::json;

/// The probe for a KDE session. `None` elsewhere, and on XWayland sessions
/// that never opted in.
pub(super) fn capture_probe(desktop: Desktop) -> Option<Probe> {
    let native_wayland = match desktop {
        Desktop::Wayland(Compositor::Other) => true,
        Desktop::XWayland(Compositor::Other) => false,
        _ => return None,
    };
    let (status, version) = doctor_status(native_wayland)?;
    let entry_required = requires_desktop_entry(version.as_ref().map(|(release, _)| *release));
    let executable = std::env::current_exe().ok();
    Some(probe(
        &status,
        version.as_ref().map(|(_, version)| version.as_str()),
        entry_required,
        executable.map(|path| canonical(&path).display().to_string()),
    ))
}

fn probe(
    status: &Status,
    version: Option<&str>,
    entry_required: bool,
    executable: Option<String>,
) -> Probe {
    let label = "KWin capture";
    let off = status.setting == Setting::Off;
    let state = match status.setting {
        Setting::Off => "off",
        Setting::On => "on",
        Setting::OverridePortalDeny => "on (override-portal-deny)",
    };
    let (entry_state, entry_path) = match &status.entry {
        Entry::None => ("missing", None),
        Entry::Current(path) => ("current", Some(path)),
        Entry::Other(path) => ("other", Some(path)),
        Entry::Ungranted(path) => ("ungranted", Some(path)),
    };
    let entry_path = entry_path.map(|path| path.display().to_string());
    let path = entry_path.as_deref().unwrap_or_default();
    // What is wrong with an entry that does not grant this executable.
    let flaw = match &status.entry {
        Entry::Other(_) => Some("names another executable"),
        Entry::Ungranted(_) => Some("doesn't grant window management and ScreenShot2"),
        Entry::None | Entry::Current(_) => None,
    };
    let scope = match version {
        Some(version) => format!("KWin {version} (6.7 and older)"),
        None => "KWin 6.7 and older".to_owned(),
    };

    let mut details = Vec::new();
    let probe = if status.kept_off {
        details.push(
            "Run `cua-driver kwin-capture on --override-portal-deny` to ignore the saved portal \
             Deny."
                .to_owned(),
        );
        if let (true, Some(flaw)) = (entry_required, flaw) {
            details.push(format!(
                "Desktop entry {path} also {flaw}; rerun `cua-driver kwin-capture on` with this \
                 binary to update it."
            ));
        } else if entry_required && status.entry == Entry::None {
            details.push(format!(
                "On {scope}, no desktop entry is registered for this executable; run \
                 `cua-driver kwin-capture on` with this binary to create it."
            ));
        }
        Probe::warn(
            label,
            "kept off by a saved desktop portal screenshot Deny (or unanswered permission store)",
        )
    } else if matches!(status.entry, Entry::Current(_)) {
        if off && entry_required {
            details.push("Run `cua-driver kwin-capture on` to enable it.".to_owned());
            Probe::ok(
                label,
                format!("off (desktop entry {path} matches this executable)"),
            )
        } else {
            Probe::ok(
                label,
                format!("{state}; desktop entry matches this executable ({path})"),
            )
        }
    } else if off && status.entry == Entry::None || !entry_required {
        let newer = match version {
            Some(version) => format!("KWin {version}"),
            None => "KWin 6.8 and newer".to_owned(),
        };
        if let Some(flaw) = flaw {
            details.push(format!(
                "Desktop entry {path} {flaw} (ignored by {newer}); rerun `cua-driver \
                 kwin-capture on` with this binary to refresh it."
            ));
        } else if off {
            details.push(
                "Run `cua-driver kwin-capture on` with this binary to enable exact KWin \
                 window listing, capture, and activation."
                    .to_owned(),
            );
        }
        if entry_required {
            Probe::ok(label, state)
        } else {
            Probe::ok(
                label,
                format!("{state} ({newer} does not require a desktop entry)"),
            )
        }
    } else {
        // KWin refuses this executable.
        details.extend(
            executable
                .filter(|_| flaw.is_some())
                .map(|executable| format!("current executable: {executable}")),
        );
        let withheld = "KWin withholds Plasma window management and ScreenShot2";
        details.push(match &status.entry {
            Entry::Other(_) => format!(
                "On {scope}, desktop-entry grants follow the registered executable path, so \
                 {withheld} from this binary."
            ),
            Entry::Ungranted(_) => format!("On {scope}, {withheld} without those grants."),
            _ => format!("On {scope}, {withheld} without a desktop entry naming this executable."),
        });
        let run = if flaw.is_some() { "rerun" } else { "run" };
        details.push(format!(
            "Run `cua-driver kwin-capture status` and {run} `cua-driver kwin-capture on` with \
             this binary."
        ));
        let message = match flaw {
            None => format!("{state}, but no desktop entry is registered for this executable"),
            Some(flaw) if off => format!("off; desktop entry {path} {flaw}"),
            Some(flaw) => format!("{state}, but desktop entry {path} {flaw}"),
        };
        Probe::warn(label, message)
    };
    let probe = probe.with_data(json!({
        "setting": status.setting.as_str(),
        "kept_off": status.kept_off,
        "entry_state": entry_state,
        "entry_path": entry_path,
        "kwin_version": version,
        "desktop_entry_required": entry_required,
    }));
    if details.is_empty() {
        probe
    } else {
        probe.with_detail(details.join("\n"))
    }
}

#[cfg(test)]
mod tests {
    use super::super::Status as Outcome;
    use super::*;

    const ENTRY: &str = "/home/u/.local/share/applications/ai.cua.driver.desktop";

    fn entries() -> [Entry; 4] {
        [
            Entry::None,
            Entry::Current(ENTRY.into()),
            Entry::Other(ENTRY.into()),
            Entry::Ungranted(ENTRY.into()),
        ]
    }

    fn check(setting: Setting, kept_off: bool, entry: Entry, version: &str) -> Probe {
        let status = Status {
            setting,
            kept_off,
            entry,
        };
        let executable = Some("/opt/tools/cua-driver-0.76.3-linux-x64".to_owned());
        probe(&status, Some(version), version < "6.8", executable)
    }

    #[test]
    fn an_older_kwin_needs_a_matching_desktop_entry() {
        let [missing, current, other, ungranted] =
            entries().map(|entry| check(Setting::On, false, entry, "6.6.7"));

        assert_eq!(current.status, Outcome::Ok);
        assert!(current.message.contains("matches this executable"));
        assert_eq!(current.data.unwrap()["entry_state"], "current");

        assert_eq!(other.status, Outcome::Warn);
        assert!(other.message.contains("names another executable"));
        let detail = other.detail.unwrap();
        for text in [
            "cua-driver-0.76.3-linux-x64",
            "KWin 6.6.7",
            "`cua-driver kwin-capture status`",
            "rerun `cua-driver kwin-capture on` with this binary",
        ] {
            assert!(detail.contains(text), "{detail}");
        }

        assert_eq!(missing.status, Outcome::Warn);
        assert!(missing.message.contains("no desktop entry"));
        let detail = missing.detail.unwrap();
        assert!(detail.contains("run `cua-driver kwin-capture on` with this binary"));

        assert_eq!(ungranted.status, Outcome::Warn);
        assert!(ungranted
            .message
            .contains("doesn't grant window management and ScreenShot2"));
        let overridden = check(Setting::OverridePortalDeny, false, Entry::None, "6.6.7");
        assert!(overridden.message.starts_with("on (override-portal-deny)"));
    }

    #[test]
    fn switched_off_is_fine_unless_a_stale_entry_is_left() {
        let [missing, current, other, ungranted] =
            entries().map(|entry| check(Setting::Off, false, entry, "6.6.7"));
        assert_eq!(
            (missing.status, missing.message.as_str()),
            (Outcome::Ok, "off")
        );
        assert_eq!(current.status, Outcome::Ok);
        assert_eq!(other.status, Outcome::Warn);
        assert!(other.message.starts_with("off; desktop entry"));
        assert_eq!(ungranted.status, Outcome::Warn);
    }

    #[test]
    fn a_newer_kwin_ignores_desktop_entries() {
        for entry in entries() {
            let probe = check(Setting::On, false, entry, "6.8.2");
            assert_eq!(probe.status, Outcome::Ok, "{probe:?}");
            assert_eq!(probe.data.unwrap()["desktop_entry_required"], false);
        }
    }

    #[test]
    fn a_portal_deny_warns_on_every_kwin_and_mentions_a_stale_entry_that_matters() {
        let other = || Entry::Other(ENTRY.into());
        let older = check(Setting::On, true, other(), "6.6.7");
        assert_eq!(older.status, Outcome::Warn);
        let detail = older.detail.unwrap();
        assert!(detail.contains("--override-portal-deny"), "{detail}");
        assert!(detail.contains("names another executable"), "{detail}");

        let newer = check(Setting::On, true, other(), "6.8.2");
        assert_eq!(newer.status, Outcome::Warn);
        assert!(!newer.detail.unwrap().contains("names another executable"));
    }
}
