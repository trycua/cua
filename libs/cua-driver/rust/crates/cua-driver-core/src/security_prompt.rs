// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! An agent may turn down an operating-system security or consent prompt, but
//! only the user may agree to one.
//!
//! "HoloWork would like to access data from other apps", a password or
//! Touch ID sheet, an accessibility-control request and a Gatekeeper warning
//! each ask for something on the user's behalf. An agent clicked Allow on the
//! first one. Input whose target window, or whose screen point, belongs to
//! such a prompt is refused with [`SECURITY_PROMPT_PROTECTED`] before any
//! event is sent, unless it can only dismiss the prompt:
//!
//! - Escape without modifiers ([`is_dismissal_key`]).
//! - One plain left press of a button that says no or closes the window
//!   ([`PromptControl::declines`]), as the platform reads that button right
//!   before the press. A button that can't be read, or whose label isn't
//!   known to decline, counts as one that agrees.
//!
//! Reading the prompt (window state, screenshots) stays allowed.
//!
//! The refusal is the `os_security_prompt` enforcement adapter in
//! [`crate::restrictions`]. It holds in every permission mode except
//! `unrestricted`, which a trusted host enables at launch for a disposable
//! machine; there input may answer the prompt (an unattended VM seed, say).
//! The dispatch boundary decides once per call ([`PromptInput::for_mode`],
//! then [`PromptInput::for_key`] or [`PromptInput::for_press`]) and hands the
//! platform the decision as a reserved argument that callers cannot set.
//!
//! The platform supplies the owner's identity; this module decides.
//!
//! - macOS: the bundle ids and process names in [`MACOS_PROMPT_OWNERS`].
//!   UserNotificationCenter also draws daemon alerts that grant nothing
//!   ("… quit unexpectedly"), so its windows count only when
//!   [`is_consent_alert`] says so. An alert the process leaves out of its
//!   window list counts unless [`is_crash_alert`] recognizes it.
//! - Windows: UAC (`consent.exe`) runs on the secure desktop, which no input
//!   from the user's desktop reaches. Windows Security credential prompts
//!   (`CredentialUIBroker.exe`) are not checked yet.
//! - Linux: polkit authentication agents and credential prompters listed in
//!   [`LINUX_PROMPT_OWNERS`] (matched by `exe`, `argv[0]`, Wayland/X11 `app_id`,
//!   or `/proc/<pid>/comm` with 15-byte kernel truncation applied strictly to
//!   `comm` and never to reverse-DNS entries). GNOME Shell's in-process polkit
//!   modal dialog and Wayland layer-shell prompts are not yet enumerated and
//!   are therefore not detected by this guard.

use crate::{
    os::{Click, Refusal, RefusalCode},
    restrictions::PermissionMode,
};
/// The enforcement adapter that owns this refusal.
pub const ADAPTER_ID: &str = "os_security_prompt";

/// The refusal code for input aimed at a security or consent prompt.
pub const SECURITY_PROMPT_PROTECTED: &str = "security_prompt_protected";

/// Whether this call may send input to a security or consent prompt.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PromptInput {
    #[default]
    Refuse,
    /// Only to press a control that [declines](PromptControl::declines). The
    /// platform proves the control before the press, and refuses without
    /// proof.
    Decline,
    Allow,
}

impl PromptInput {
    /// The `os_security_prompt` adapter's decision for `mode`.
    pub fn for_mode(mode: PermissionMode) -> Self {
        if mode == PermissionMode::Unrestricted {
            Self::Allow
        } else {
            Self::Refuse
        }
    }

    /// The decision for one press of `key` with `modifiers`.
    pub(crate) fn for_key(self, key: &str, modifiers: &[String]) -> Self {
        if is_dismissal_key(key, modifiers) {
            Self::Allow
        } else {
            self
        }
    }

    /// The decision for `click`. Only one plain left press can decline.
    pub(crate) fn for_press(self, click: &Click) -> Self {
        let plain = click.button == "left"
            && click.count == 1
            && click.action == "press"
            && click.modifiers.is_empty()
            && click.hold.is_none();
        match self {
            Self::Refuse if plain => Self::Decline,
            decided => decided,
        }
    }
}

/// Whether the key can only dismiss a prompt. Escape stands for a dialog's
/// Cancel, and never for its default button.
pub fn is_dismissal_key(key: &str, modifiers: &[String]) -> bool {
    modifiers.is_empty()
        && ["escape", "esc"]
            .iter()
            .any(|name| key.trim().eq_ignore_ascii_case(name))
}

/// Button labels that turn a prompt down or close it, in lowercase. The
/// platform adds what it knows (macOS: its own prompts' labels in every
/// language). OK, Ignore and Continue are left out on purpose: they can let
/// the prompt's request go ahead.
const DECLINING_LABELS: &[&str] = &[
    // English. Done closes Gatekeeper's "Not Opened" warning.
    "cancel",
    "close",
    "dismiss",
    "deny",
    "decline",
    "don't allow",
    "do not allow",
    "not now",
    "later",
    "no",
    "done",
    // Spanish, Portuguese
    "cancelar",
    "cerrar",
    "fechar",
    // French
    "annuler",
    "fermer",
    // German
    "abbrechen",
    "schließen",
    // Italian
    "annulla",
    "chiudi",
    // Dutch
    "annuleer",
    "annuleren",
    "sluit",
    "sluiten",
    // Japanese
    "キャンセル",
    "閉じる",
    // Chinese
    "取消",
    "关闭",
    "關閉",
    // Korean
    "취소",
    "닫기",
];

/// One control of a prompt, as the platform reads it at the time of the press.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PromptControl {
    pub is_button: bool,
    /// The window's own close button, which has no label.
    pub closes_window: bool,
    /// Its title, else its description.
    pub label: Option<String>,
}

impl PromptControl {
    /// Whether pressing this control can only turn the prompt down or close
    /// it. The whole label must match, so "Don't Allow" declines and "Cancel
    /// and Allow" does not. `system_labels` are more labels that decline.
    pub fn declines(&self, system_labels: &[String]) -> bool {
        let normalized = |label: &str| label.trim().replace('\u{2019}', "'").to_lowercase();
        self.is_button
            && (self.closes_window
                || self.label.as_deref().is_some_and(|label| {
                    let label = normalized(label);
                    DECLINING_LABELS.contains(&label.as_str())
                        || system_labels.iter().any(|known| normalized(known) == label)
                }))
    }
}
/// The macOS processes that draw security and consent prompts: bundle id and
/// executable name. Either one matches.
pub const MACOS_PROMPT_OWNERS: &[(&str, &str)] = &[
    // Privacy (TCC) consent alerts such as "would like to access data from
    // other apps". Its other alerts are filtered by `is_consent_alert`.
    (MACOS_NOTIFICATION_CENTER.0, MACOS_NOTIFICATION_CENTER.1),
    // Administrator password, keychain and authorization sheets.
    ("com.apple.SecurityAgent", "SecurityAgent"),
    // "… would like to control this computer using accessibility features".
    (
        "com.apple.accessibility.universalAccessAuthWarn",
        "universalAccessAuthWarn",
    ),
    // Touch ID and password prompts of LocalAuthentication.
    ("com.apple.LocalAuthentication.UIAgent", "coreautha"),
    // The same prompts drawn inside another app's window, such as a System Settings pane.
    (
        "com.apple.LocalAuthenticationRemoteService",
        "LocalAuthenticationRemoteService",
    ),
    // Gatekeeper and quarantine warnings ("… downloaded from the Internet").
    ("com.apple.coreservices.uiagent", "CoreServicesUIAgent"),
    // Location access requests.
    ("com.apple.CoreLocationAgent", "CoreLocationAgent"),
];

/// UserNotificationCenter: it draws privacy consent alerts and also daemon
/// alerts that grant nothing.
pub const MACOS_NOTIFICATION_CENTER: (&str, &str) =
    ("com.apple.UserNotificationCenter", "UserNotificationCenter");

/// How a process's windows are treated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptOwner {
    /// Not a prompt owner.
    None,
    /// Every window it draws is a prompt.
    Always,
    /// A window is a prompt only if [`is_consent_alert`] says so.
    ConsentAlertsOnly,
}

/// How a window owned by a process with this bundle id or executable name
/// is treated.
pub fn macos_prompt_owner(bundle_id: Option<&str>, process_name: Option<&str>) -> PromptOwner {
    let matches =
        |(bundle, name): (&str, &str)| bundle_id == Some(bundle) || process_name == Some(name);
    if matches(MACOS_NOTIFICATION_CENTER) {
        PromptOwner::ConsentAlertsOnly
    } else if MACOS_PROMPT_OWNERS.iter().any(|owner| matches(*owner)) {
        PromptOwner::Always
    } else {
        PromptOwner::None
    }
}

/// Linux polkit authentication agents and desktop credential prompters whose
/// windows grant privilege escalation or unlock secrets on the user's behalf.
///
/// `cosmic-osd` is intentionally excluded because it also renders routine
/// non-security overlays (volume, brightness, airplane mode) and runs as a
/// Wayland layer-shell surface. GNOME Shell's in-process polkit modal dialog
/// and Wayland layer-shell prompts are not yet enumerated.
pub const LINUX_PROMPT_OWNERS: &[&str] = &[
    // Polkit authentication agents across Wayland & X11 desktops.
    "polkit-gnome-authentication-agent-1",
    "polkit-kde-authentication-agent-1",
    "org.kde.polkit-kde-authentication-agent-1",
    "polkit-mate-authentication-agent-1",
    "lxpolkit",
    "lxqt-policykit-agent",
    "xfce-polkit",
    "hyprpolkitagent",
    "pantheon-agent-polkit",
    "io.elementary.desktop.agent-polkit",
    "soteria",
    "ukui-polkit",
    "polkit-dumb-agent",
    "budgie-polkit-dialog",
    "dde-polkit-agent",
    // Desktop keyring, GPG pinentry, and SSH askpass prompts.
    "gcr-prompter",
    "gcr4-prompter",
    "kwalletd5",
    "kwalletd6",
    "ksecretd",
    "pinentry",
    "pinentry-gtk",
    "pinentry-gtk-2",
    "pinentry-gtk3",
    "pinentry-gtk-3",
    "pinentry-gnome3",
    "pinentry-qt",
    "pinentry-qt5",
    "pinentry-qt6",
    "pinentry-fltk",
    "pinentry-curses",
    "pinentry-tty",
    "ksshaskpass",
    "ssh-askpass",
    "gnome-ssh-askpass",
    "gnome-ssh-askpass2",
    "gnome-ssh-askpass3",
    "ssh-askpass-gnome",
    "seahorse-ssh-askpass",
    "x11-ssh-askpass",
    "lxqt-openssh-askpass",
];

/// Kernel `TASK_COMM_LEN - 1` maximum byte length of `/proc/<pid>/comm`.
const LINUX_COMM_MAX_LEN: usize = 15;

/// Process identity fields inspected for a Linux window or PID.
///
/// Every available candidate is checked instead of short-circuiting on `exe`,
/// so wrapper scripts (`#!/bin/sh` or `exec -a`) still match through `argv0`
/// or `comm`. Only `comm` is eligible for 15-byte kernel truncation matching,
/// and never against reverse-DNS entries containing `.`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LinuxProcessIdentity<'a> {
    pub app_id: Option<&'a str>,
    pub exe: Option<&'a str>,
    pub argv0: Option<&'a str>,
    pub comm: Option<&'a str>,
}

fn matches_linux_owner(owners: &[&str], candidate: &str, allow_comm_truncation: bool) -> bool {
    if candidate.is_empty() {
        return false;
    }
    owners.iter().any(|owner| {
        owner.eq_ignore_ascii_case(candidate)
            || (allow_comm_truncation
                // Reverse-DNS names share common 15-byte prefixes such as
                // `io.elementary.d`, which would collide with unrelated apps
                // like `io.elementary.desktop.appcenter`.
                && !owner.contains('.')
                && candidate.len() == LINUX_COMM_MAX_LEN
                && owner.len() > LINUX_COMM_MAX_LEN
                && owner
                    .as_bytes()
                    .get(..LINUX_COMM_MAX_LEN)
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case(candidate.as_bytes())))
    })
}

fn matching_owner_in<'a>(owners: &[&str], identity: &LinuxProcessIdentity<'a>) -> Option<&'a str> {
    for (candidate, allow_comm_truncation, strip_path) in [
        (identity.exe, false, true),
        (identity.argv0, false, true),
        (identity.app_id, false, false),
        (identity.comm, true, false),
    ] {
        let Some(raw) = candidate else {
            continue;
        };
        let normalized = if strip_path {
            raw.rsplit('/').next().unwrap_or(raw).trim()
        } else {
            raw.trim()
        };
        if matches_linux_owner(owners, normalized, allow_comm_truncation) {
            return Some(normalized);
        }
    }
    None
}

/// Return the first matching Linux prompt owner label (polkit or credential)
/// from `identity`, preferring untruncated `exe`/`argv0`/`app_id` over `comm`.
pub fn matching_linux_prompt_owner<'a>(identity: &LinuxProcessIdentity<'a>) -> Option<&'a str> {
    matching_owner_in(LINUX_PROMPT_OWNERS, identity)
}

/// How a Linux window owned by a process with this `app_id`/WM_CLASS or exact
/// executable basename is treated. Does not apply 15-byte `comm` truncation;
/// use [`matching_linux_prompt_owner`] with [`LinuxProcessIdentity`] when also
/// inspecting `/proc/<pid>/comm` and `argv[0]`.
pub fn linux_prompt_owner(app_id: Option<&str>, process_name: Option<&str>) -> PromptOwner {
    if matching_linux_prompt_owner(&LinuxProcessIdentity {
        app_id,
        exe: process_name,
        argv0: None,
        comm: None,
    })
    .is_some()
    {
        PromptOwner::Always
    } else {
        PromptOwner::None
    }
}

/// What a UserNotificationCenter alert shows, as far as the decision needs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AlertContent {
    /// Whether the alert has a secure (password) text field.
    pub has_secure_field: bool,
    /// Each button's label (its title, else its description); empty for a
    /// button whose label could not be read.
    pub button_titles: Vec<String>,
}

/// Whether an alert asks for consent: it takes a password, or one of its
/// buttons carries a label the system uses for its consent prompts (in the
/// user's language, from the system's own strings). Only an alert read in
/// full, whose buttons all have labels and none of them a consent label, is
/// not a consent alert: unreadable content, no buttons, a button without a
/// label, or no known labels at all count as consent.
pub fn is_consent_alert(content: Option<&AlertContent>, consent_labels: &[String]) -> bool {
    let Some(content) = content else {
        return true;
    };
    let titles: Vec<&str> = content
        .button_titles
        .iter()
        .map(|title| title.trim())
        .collect();
    content.has_secure_field
        || titles.is_empty()
        || titles.iter().any(|title| title.is_empty())
        || consent_labels.is_empty()
        || titles
            .iter()
            .any(|title| consent_labels.iter().any(|label| label == title))
}

/// Whether an alert is a crash report ("… quit unexpectedly"): not a consent
/// alert, and every button is one of the crash reporter's own
/// (`report_labels`: Reopen, Ignore, Report…) or Help. At least one must be
/// the crash reporter's. Unlike [`is_consent_alert`] this has to recognize the
/// alert, so an unknown one is not a crash report.
pub fn is_crash_alert(
    content: Option<&AlertContent>,
    consent_labels: &[String],
    report_labels: &[String],
    help_labels: &[String],
) -> bool {
    let Some(alert) = content else {
        return false;
    };
    let has = |labels: &[String], title: &String| labels.iter().any(|label| label == title.trim());
    !is_consent_alert(content, consent_labels)
        && alert
            .button_titles
            .iter()
            .any(|title| has(report_labels, title))
        && alert
            .button_titles
            .iter()
            .all(|title| has(report_labels, title) || has(help_labels, title))
}

/// The refusal for input aimed at a prompt of `owner` (its process name), in
/// the authorization refusal shape.
pub fn refusal(owner: &str) -> Refusal {
    Refusal::new(
        RefusalCode::SecurityPromptProtected,
        format!(
            "a system prompt of {owner} asks the user for access, so only the user may agree to \
             it. To dismiss it, press escape or click its Cancel, Close or Don't Allow button by \
             element_token"
        ),
    )
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linux_prompt_owners_truncate_strictly_on_non_rdns_comm() {
        assert_eq!(
            matching_linux_prompt_owner(&LinuxProcessIdentity {
                comm: Some("polkit-gnome-au"),
                ..Default::default()
            }),
            Some("polkit-gnome-au")
        );
        assert_eq!(
            matching_linux_prompt_owner(&LinuxProcessIdentity {
                comm: Some("polkit-kde-auth"),
                ..Default::default()
            }),
            Some("polkit-kde-auth")
        );
        // Truncation never applies to `app_id`, `exe`, or `argv0`.
        assert_eq!(
            linux_prompt_owner(Some("polkit-gnome-au"), None),
            PromptOwner::None
        );
        assert_eq!(
            linux_prompt_owner(None, Some("polkit-gnome-au")),
            PromptOwner::None
        );
        assert_eq!(
            matching_linux_prompt_owner(&LinuxProcessIdentity {
                argv0: Some("/usr/lib/polkit-gnome/polkit-gnome-au"),
                ..Default::default()
            }),
            None
        );
        // Truncation never applies to reverse-DNS entries, so unrelated
        // elementary/KDE apps sharing a 15-byte prefix cannot collide.
        for truncated_rdns in ["io.elementary.d", "org.kde.polkit-"] {
            assert_eq!(
                matching_linux_prompt_owner(&LinuxProcessIdentity {
                    comm: Some(truncated_rdns),
                    ..Default::default()
                }),
                None,
                "{truncated_rdns}"
            );
        }
        assert_eq!(
            matching_linux_prompt_owner(&LinuxProcessIdentity {
                app_id: Some("io.elementary.desktop.appcenter"),
                exe: Some("/usr/bin/io.elementary.desktop.appcenter"),
                comm: Some("io.elementary.d"),
                ..Default::default()
            }),
            None
        );
        assert_eq!(
            linux_prompt_owner(Some("io.elementary.desktop.agent-polkit"), None),
            PromptOwner::Always
        );
        assert_eq!(
            linux_prompt_owner(Some("org.kde.polkit-kde-authentication-agent-1"), None),
            PromptOwner::Always
        );
        assert_eq!(
            matching_linux_prompt_owner(&LinuxProcessIdentity {
                comm: Some("short-prefix"),
                ..Default::default()
            }),
            None
        );
    }

    #[test]
    fn linux_prompt_owners_inspect_all_identity_candidates_for_wrappers() {
        // `#!/bin/sh` wrapper script: `exe` is the shell, `comm` names the script.
        assert_eq!(
            matching_linux_prompt_owner(&LinuxProcessIdentity {
                exe: Some("/usr/bin/dash"),
                argv0: Some("/bin/sh"),
                comm: Some("ssh-askpass"),
                ..Default::default()
            }),
            Some("ssh-askpass")
        );
        // Wrapper invoked with `exec -a`: `argv0` names the prompt.
        assert_eq!(
            matching_linux_prompt_owner(&LinuxProcessIdentity {
                exe: Some("/usr/bin/dash"),
                argv0: Some("/usr/bin/pinentry"),
                comm: Some("dash"),
                ..Default::default()
            }),
            Some("pinentry")
        );
        // Untruncated `exe` is preferred over truncated `comm` for reporting.
        assert_eq!(
            matching_linux_prompt_owner(&LinuxProcessIdentity {
                exe: Some("/usr/lib/polkit-gnome/polkit-gnome-authentication-agent-1"),
                comm: Some("polkit-gnome-au"),
                ..Default::default()
            }),
            Some("polkit-gnome-authentication-agent-1")
        );
    }

    #[test]
    fn linux_prompt_owners_match_polkit_and_credential_agents() {
        for owner in [
            "polkit-gnome-authentication-agent-1",
            "hyprpolkitagent",
            "budgie-polkit-dialog",
            "dde-polkit-agent",
            "gcr-prompter",
            "pinentry-qt6",
            "pinentry-gtk3",
            "pinentry-gtk-3",
            "gnome-ssh-askpass2",
            "gnome-ssh-askpass3",
            "ssh-askpass-gnome",
            "seahorse-ssh-askpass",
        ] {
            assert_eq!(
                linux_prompt_owner(None, Some(owner)),
                PromptOwner::Always,
                "{owner}"
            );
        }
        assert_eq!(
            linux_prompt_owner(
                None,
                Some("/usr/lib/polkit-gnome/polkit-gnome-authentication-agent-1")
            ),
            PromptOwner::Always
        );
        assert_eq!(
            linux_prompt_owner(Some("kitty"), Some("kitty")),
            PromptOwner::None
        );
        // `cosmic-osd` also draws non-security volume/brightness overlays.
        assert_eq!(
            linux_prompt_owner(Some("cosmic-osd"), Some("cosmic-osd")),
            PromptOwner::None
        );
    }

    #[test]
    fn prompt_owners_match_by_bundle_id_or_process_name() {
        assert_eq!(
            macos_prompt_owner(None, Some("SecurityAgent")),
            PromptOwner::Always
        );
        assert_eq!(
            macos_prompt_owner(Some(""), Some("coreautha")),
            PromptOwner::Always
        );
        assert_eq!(
            macos_prompt_owner(None, Some("LocalAuthenticationRemoteService")),
            PromptOwner::Always
        );
        assert_eq!(
            macos_prompt_owner(Some("com.apple.coreservices.uiagent"), None),
            PromptOwner::Always
        );
        assert_eq!(
            macos_prompt_owner(Some("com.apple.UserNotificationCenter"), None),
            PromptOwner::ConsentAlertsOnly
        );
        for (bundle, name) in [
            (Some("com.apple.finder"), Some("Finder")),
            (Some("com.apple.systempreferences"), Some("System Settings")),
            (
                Some("com.apple.usernotificationcenter"),
                Some("securityagent"),
            ),
            (None, None),
        ] {
            assert_eq!(
                macos_prompt_owner(bundle, name),
                PromptOwner::None,
                "{bundle:?} {name:?}"
            );
        }
    }

    #[test]
    fn only_consent_alerts_of_the_notification_center_are_prompts() {
        let labels = vec!["Allow".to_owned(), "Don’t Allow".to_owned()];
        let alert = |buttons: &[&str], secure: bool| AlertContent {
            has_secure_field: secure,
            button_titles: buttons.iter().map(|title| (*title).to_owned()).collect(),
        };
        // "Allow “Lume” to find devices on local networks?"
        assert!(is_consent_alert(
            Some(&alert(&["Don’t Allow", "Allow"], false)),
            &labels
        ));
        // "CuaSpacesMac quit unexpectedly.": its icon button reads as "Help".
        assert!(!is_consent_alert(
            Some(&alert(&["Help", "Ignore", "Report…"], false)),
            &labels
        ));
        assert!(
            is_consent_alert(Some(&alert(&["", "Ignore"], false)), &labels),
            "a button without a label could be the consent button"
        );
        assert!(is_consent_alert(Some(&alert(&["OK"], true)), &labels));
        assert!(
            is_consent_alert(None, &labels),
            "unreadable content fails closed"
        );
        assert!(
            is_consent_alert(Some(&alert(&[], false)), &labels),
            "an alert with no buttons read fails closed"
        );
        assert!(
            is_consent_alert(Some(&alert(&["Ignore"], false)), &[]),
            "without the system's labels nothing can be ruled out"
        );
    }

    #[test]
    fn a_crash_alert_is_recognized_only_by_the_crash_reporters_own_buttons() {
        let owned = |labels: &[&str]| -> Vec<String> {
            labels.iter().map(|label| (*label).to_owned()).collect()
        };
        let consent = owned(&["Allow", "Don’t Allow", "Manage"]);
        let report = owned(&["Reopen", "Ignore", "Report…", "Ignorieren"]);
        let help = owned(&["Help", "Hilfe"]);
        let alert = |buttons: &[&str], secure: bool| AlertContent {
            has_secure_field: secure,
            button_titles: owned(buttons),
        };
        let crash =
            |content: Option<&AlertContent>| is_crash_alert(content, &consent, &report, &help);
        for buttons in [
            &["Reopen", "Ignore", "Report…", "Help"][..],
            &["Help", "Ignore", "Report…"],
            &["Ignore", "Report…"],
            &[" Ignore "],
            &["Hilfe", "Ignorieren"],
        ] {
            assert!(crash(Some(&alert(buttons, false))), "{buttons:?}");
        }
        for buttons in [
            &["Don’t Allow", "Allow"][..],
            &["Ignore", "Allow"],
            &["Ignore", "Report…", "Manage"],
            // Unknown alerts, and labels that only resemble a crash alert's.
            &["OK"],
            &["Ignore", "OK"],
            &["Ignore", "Open System Settings"],
            &["Ignore and Allow"],
            &["Help"],
            &["Ignore", ""],
            &[],
        ] {
            assert!(!crash(Some(&alert(buttons, false))), "{buttons:?}");
        }
        assert!(!crash(Some(&alert(&["Ignore", "Report…"], true))));
        assert!(!crash(None), "unreadable content is not a crash alert");
        let ignore = alert(&["Ignore", "Report…"], false);
        assert!(!is_crash_alert(Some(&ignore), &[], &report, &help));
        assert!(!is_crash_alert(Some(&ignore), &consent, &[], &help));
    }

    #[test]
    fn only_unrestricted_mode_lets_input_reach_a_prompt() {
        assert_eq!(
            PromptInput::for_mode(PermissionMode::Standard),
            PromptInput::Refuse
        );
        assert_eq!(
            PromptInput::for_mode(PermissionMode::Bounded),
            PromptInput::Refuse
        );
        assert_eq!(
            PromptInput::for_mode(PermissionMode::Unrestricted),
            PromptInput::Allow
        );
    }

    #[test]
    fn escape_alone_dismisses_a_prompt() {
        for key in ["escape", "Esc", "ESCAPE"] {
            assert_eq!(PromptInput::Refuse.for_key(key, &[]), PromptInput::Allow);
        }
        for key in ["return", "enter", "space", "tab", "y", "", "escape+return"] {
            assert_eq!(PromptInput::Refuse.for_key(key, &[]), PromptInput::Refuse);
        }
        let held = ["cmd".to_owned()];
        assert_eq!(
            PromptInput::Refuse.for_key("escape", &held),
            PromptInput::Refuse
        );
    }

    #[test]
    fn only_one_plain_left_press_may_try_to_decline() {
        let click = |change: fn(&mut Click)| {
            let mut click = Click {
                button: "left".into(),
                count: 1,
                modifiers: Vec::new(),
                action: "press".into(),
                debug_image_out: None,
                recorded: None,
                hold: None,
            };
            change(&mut click);
            click
        };
        let plain = click(|_| {});
        assert_eq!(PromptInput::Refuse.for_press(&plain), PromptInput::Decline);
        assert_eq!(PromptInput::Allow.for_press(&plain), PromptInput::Allow);
        for other in [
            click(|c| c.button = "right".into()),
            click(|c| c.count = 2),
            click(|c| c.modifiers = vec!["cmd".into()]),
            click(|c| c.action = "show_menu".into()),
            click(|c| c.hold = Some(crate::os::Hold::Down)),
        ] {
            assert_eq!(PromptInput::Refuse.for_press(&other), PromptInput::Refuse);
        }
    }

    #[test]
    fn a_control_declines_only_by_a_whole_known_label_or_as_the_close_button() {
        let button = |label: &str| PromptControl {
            is_button: true,
            closes_window: false,
            label: Some(label.to_owned()),
        };
        let system = ["Nicht erlauben".to_owned()];
        for label in [
            "Cancel",
            " cancel ",
            "Close",
            "Dismiss",
            "Deny",
            "Don’t Allow",
            "Don't Allow",
            "Not Now",
            "No",
            "Done",
            "Nicht erlauben",
        ] {
            assert!(button(label).declines(&system), "{label}");
        }
        for label in [
            "",
            "Allow",
            "OK",
            "Open",
            "Open Anyway",
            "Always Allow",
            "Authenticate",
            "Unlock",
            "Install",
            "Continue",
            "Ignore",
            "Open System Settings",
            "Move to Trash",
            "Cancel and Allow",
            "Now",
        ] {
            assert!(!button(label).declines(&system), "{label}");
        }
        let unnamed = PromptControl {
            label: None,
            ..button("")
        };
        assert!(!unnamed.declines(&system));
        assert!(PromptControl {
            closes_window: true,
            ..unnamed
        }
        .declines(&[]));
        assert!(
            !PromptControl {
                is_button: false,
                ..button("Cancel")
            }
            .declines(&[]),
            "text that reads Cancel is not a button"
        );
    }

    #[test]
    fn the_refusal_uses_the_authorization_shape() {
        let result = refusal("SecurityAgent");
        let structured = result.fields();
        assert_eq!(structured["status"], "refused");
        assert_eq!(structured["refusal"]["code"], SECURITY_PROMPT_PROTECTED);
        assert!(result.to_string().contains("SecurityAgent"));
    }
}
