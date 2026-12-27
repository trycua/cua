// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Operating-system security and consent prompts are the user's to answer.
//!
//! "HoloWork would like to access data from other apps", a password or
//! Touch ID sheet, an accessibility-control request and a Gatekeeper warning
//! each grant or refuse access on the user's behalf. An agent clicked Allow
//! on the first one. Input whose target window, or whose screen point,
//! belongs to such a prompt is refused with [`SECURITY_PROMPT_PROTECTED`]
//! before any event is sent. Reading the prompt (window state, screenshots)
//! stays allowed.
//!
//! The refusal is the `os_security_prompt` enforcement adapter in
//! [`crate::authorization`]. It holds in every permission mode except
//! `unrestricted`, which a trusted host enables at launch for a disposable
//! machine; there input may answer the prompt (an unattended VM seed, say).
//! The dispatch boundary decides once per call ([`PromptInput::for_mode`])
//! and hands the platform the decision as a reserved argument that callers
//! cannot set.
//!
//! The platform supplies the owner's identity; this module decides.
//!
//! - macOS: the bundle ids and process names in [`MACOS_PROMPT_OWNERS`].
//!   UserNotificationCenter also draws daemon alerts that grant nothing
//!   ("… quit unexpectedly"), so its windows count only when
//!   [`is_consent_alert`] says so.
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
    authorization::{ModeBehavior, PermissionMode},
    os_backend::{DesktopTool, OsBackend, Refusal},
    protocol::ToolResult,
    recording::DispatchClick,
    tool::{ProtectedResourceOwnership, ProtectedResourceScopeError, Tool, ToolDef},
};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::{future::Future, sync::Arc};

/// The enforcement adapter that owns this refusal.
pub const ADAPTER_ID: &str = "os_security_prompt";

/// The refusal code for input aimed at a security or consent prompt.
pub const SECURITY_PROMPT_PROTECTED: &str = "security_prompt_protected";

/// Reserved argument the dispatch boundary sets when the call's permission
/// mode lets input reach a prompt. Reserved (`_`) arguments are stripped from
/// caller input before dispatch, so only the boundary can set it.
pub const ALLOW_ARG: &str = "_security_prompt_input_allowed";

/// Whether this call may send input to a security or consent prompt.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PromptInput {
    #[default]
    Refuse,
    Allow,
}

impl PromptInput {
    /// The `os_security_prompt` adapter's decision for `mode`.
    pub fn for_mode(mode: PermissionMode) -> Self {
        let adapter = crate::authorization::enforcement_adapter(ADAPTER_ID)
            .expect("the os_security_prompt adapter is declared");
        match adapter.profile_behavior.for_mode(mode) {
            ModeBehavior::Allow => Self::Allow,
            ModeBehavior::Deny | ModeBehavior::RequireGrant | ModeBehavior::AllowWithoutGrant => {
                Self::Refuse
            }
        }
    }

    /// The decision the dispatch boundary left on a call's arguments. A call
    /// that did not pass through the boundary is refused.
    pub fn from_args(args: &Value) -> Self {
        if args.get(ALLOW_ARG).and_then(Value::as_bool) == Some(true) {
            Self::Allow
        } else {
            Self::Refuse
        }
    }

    /// Record the decision on the dispatched arguments.
    pub fn stamp(self, args: &mut Value) {
        if let (Self::Allow, Some(object)) = (self, args.as_object_mut()) {
            object.insert(ALLOW_ARG.to_owned(), Value::Bool(true));
        }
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

/// The refusal for input aimed at a prompt of `owner` (its process name), in
/// the authorization refusal shape.
pub fn refusal(owner: &str) -> Refusal {
    let message = format!(
        "That window is a system security or consent prompt ({owner}), so nothing was sent. \
         Answering it grants or refuses access on the user's behalf: leave it to the user."
    );
    let fields = json!({
        "status": "refused",
        "refusal": {
            "code": SECURITY_PROMPT_PROTECTED,
            "message": message,
            "owner": owner,
        },
    });
    Refusal::reported(message, fields)
}

/// A tool the guard can stop. Only well-formed commands need the display-wide
/// prompt check: polling `check` is the first operation that can enumerate
/// windows.
pub trait PromptTarget: Tool {
    fn invoke_protected(
        &self,
        args: Value,
        check: impl Future<Output = Result<(), Refusal>> + Send,
        click: Option<Arc<DispatchClick>>,
    ) -> impl Future<Output = ToolResult> + Send {
        async move {
            match check.await {
                Ok(()) => self.invoke_recorded(args, click).await,
                Err(refusal) => refusal.into(),
            }
        }
    }
}

impl<B: OsBackend> PromptTarget for DesktopTool<B> {
    async fn invoke_protected(
        &self,
        args: Value,
        check: impl Future<Output = Result<(), Refusal>> + Send,
        click: Option<Arc<DispatchClick>>,
    ) -> ToolResult {
        self.invoke_checked(args, check, click).await
    }
}

/// Refuses input at tool entry on displays that can't keep synthetic input
/// away from a prompt. The process check precedes validation, and the
/// display-wide check follows it.
pub struct SecurityPromptGuardTool<T> {
    inner: T,
    /// The prompt owner a process is, if it is one.
    owner_of_pid: fn(u32) -> Option<String>,
    /// The owner of a prompt that a call's input could reach, read on a
    /// blocking worker. It names one when it can't tell.
    owner_in_reach: fn(&Value) -> Option<String>,
}

impl<T: PromptTarget> SecurityPromptGuardTool<T> {
    pub fn new(
        inner: T,
        owner_of_pid: fn(u32) -> Option<String>,
        owner_in_reach: fn(&Value) -> Option<String>,
    ) -> Self {
        Self {
            inner,
            owner_of_pid,
            owner_in_reach,
        }
    }
}

#[async_trait]
impl<T: PromptTarget> Tool for SecurityPromptGuardTool<T> {
    fn def(&self) -> &ToolDef {
        self.inner.def()
    }

    fn has_independent_input_lane(&self, args: &Value) -> bool {
        self.inner.has_independent_input_lane(args)
    }

    async fn protected_resource_ownership(
        &self,
        adapter_id: &str,
        args: &Value,
    ) -> ProtectedResourceOwnership {
        self.inner
            .protected_resource_ownership(adapter_id, args)
            .await
    }

    async fn protected_resource_scope(
        &self,
        adapter_id: &str,
        args: &Value,
    ) -> Result<Option<Value>, ProtectedResourceScopeError> {
        self.inner.protected_resource_scope(adapter_id, args).await
    }

    async fn validate_protected_resource_scope(
        &self,
        adapter_id: &str,
        args: &Value,
        approved_scope: &Value,
    ) -> Result<(), ProtectedResourceScopeError> {
        self.inner
            .validate_protected_resource_scope(adapter_id, args, approved_scope)
            .await
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        self.invoke_recorded(args, None).await
    }

    async fn invoke_recorded(&self, args: Value, click: Option<Arc<DispatchClick>>) -> ToolResult {
        if PromptInput::from_args(&args) == PromptInput::Allow {
            return self.inner.invoke_recorded(args, click).await;
        }
        let pid = args["pid"].as_u64().and_then(|pid| pid.try_into().ok());
        if let Some(owner) = pid.and_then(self.owner_of_pid) {
            return refusal(&owner).into();
        }
        let (owner_in_reach, checked) = (self.owner_in_reach, args.clone());
        let check = async move {
            let owner = crate::desktop_state::spawn_blocking(move || owner_in_reach(&checked))
                .await
                .unwrap_or_else(|error| {
                    tracing::error!("security prompt guard task failed closed: {error}");
                    Some("linux_security_prompt_check_failed".into())
                });
            owner.map_or(Ok(()), |owner| Err(refusal(&owner)))
        };
        self.inner.invoke_protected(args, check, click).await
    }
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
    fn the_decision_round_trips_through_the_reserved_argument() {
        let mut args = json!({"x": 1});
        PromptInput::Refuse.stamp(&mut args);
        assert_eq!(PromptInput::from_args(&args), PromptInput::Refuse);
        PromptInput::Allow.stamp(&mut args);
        assert_eq!(PromptInput::from_args(&args), PromptInput::Allow);
        assert_eq!(PromptInput::from_args(&json!({})), PromptInput::Refuse);
        assert!(
            ALLOW_ARG.starts_with('_'),
            "callers must not be able to set it"
        );
    }

    #[test]
    fn the_refusal_uses_the_authorization_shape() {
        let result = refusal("SecurityAgent");
        let structured = result.fields();
        assert_eq!(structured["status"], "refused");
        assert_eq!(structured["refusal"]["code"], SECURITY_PROMPT_PROTECTED);
        assert_eq!(structured["refusal"]["owner"], "SecurityAgent");
    }

    #[tokio::test]
    async fn guard_wrapper_forwards_defaulted_tool_methods() {
        struct CustomTool {
            def: ToolDef,
        }

        #[async_trait]
        impl Tool for CustomTool {
            fn def(&self) -> &ToolDef {
                &self.def
            }

            fn has_independent_input_lane(&self, args: &Value) -> bool {
                args.get("independent").and_then(Value::as_bool) == Some(true)
            }

            async fn protected_resource_ownership(
                &self,
                _adapter_id: &str,
                _args: &Value,
            ) -> ProtectedResourceOwnership {
                ProtectedResourceOwnership::DriverOwned
            }

            async fn protected_resource_scope(
                &self,
                _adapter_id: &str,
                _args: &Value,
            ) -> Result<Option<Value>, ProtectedResourceScopeError> {
                Ok(Some(json!({"pid": 77})))
            }

            async fn validate_protected_resource_scope(
                &self,
                _adapter_id: &str,
                _args: &Value,
                approved_scope: &Value,
            ) -> Result<(), ProtectedResourceScopeError> {
                if approved_scope == &json!({"custom_ok": true}) {
                    Ok(())
                } else {
                    Err("custom validation failure".into())
                }
            }

            async fn invoke(&self, _args: Value) -> ToolResult {
                ToolResult::text("ok")
            }
        }

        impl PromptTarget for CustomTool {}
        let wrapped = SecurityPromptGuardTool::new(
            CustomTool {
                def: ToolDef {
                    name: "drag".into(),
                    description: "test".into(),
                    input_schema: json!({"type": "object"}),
                    read_only: false,
                    destructive: true,
                    idempotent: false,
                    open_world: false,
                },
            },
            |_| None,
            |_| None,
        );

        assert!(wrapped.has_independent_input_lane(&json!({"independent": true})));
        assert!(!wrapped.has_independent_input_lane(&json!({"independent": false})));
        assert_eq!(
            wrapped
                .protected_resource_ownership("adapter", &json!({}))
                .await,
            ProtectedResourceOwnership::DriverOwned
        );
        assert_eq!(
            wrapped
                .protected_resource_scope("adapter", &json!({}))
                .await,
            Ok(Some(json!({"pid": 77})))
        );
        assert_eq!(
            wrapped
                .validate_protected_resource_scope(
                    "adapter",
                    &json!({}),
                    &json!({"custom_ok": true})
                )
                .await,
            Ok(())
        );
        assert_eq!(
            wrapped
                .validate_protected_resource_scope("adapter", &json!({}), &json!({"pid": 77}))
                .await,
            Err(ProtectedResourceScopeError::from(
                "custom validation failure"
            ))
        );
    }

    /// The guard checks the process, then the tool its arguments, and only then
    /// anything looks at the display. The fakes read their verdicts from the
    /// call: `display` is what the display check finds.
    #[tokio::test]
    async fn the_guard_orders_process_arguments_and_display_checks() {
        struct Recording(ToolDef);

        #[async_trait]
        impl Tool for Recording {
            fn def(&self) -> &ToolDef {
                &self.0
            }
            async fn invoke(&self, _args: Value) -> ToolResult {
                ToolResult::text("ok")
            }
        }

        impl PromptTarget for Recording {
            async fn invoke_protected(
                &self,
                args: Value,
                check: impl Future<Output = Result<(), Refusal>> + Send,
                _click: Option<Arc<DispatchClick>>,
            ) -> ToolResult {
                if args["element_token"].is_null() {
                    return ToolResult::error("no token");
                }
                match check.await {
                    Ok(()) => self.invoke(args).await,
                    Err(refusal) => refusal.into(),
                }
            }
        }

        let guard = SecurityPromptGuardTool::new(
            Recording(ToolDef {
                name: "set_value".into(),
                description: "test".into(),
                input_schema: json!({"type": "object"}),
                read_only: false,
                destructive: true,
                idempotent: false,
                open_world: true,
            }),
            |pid| (pid == 4242).then(|| "hyprpolkitagent".to_owned()),
            |args| {
                let found = args["display"].as_str().expect("the display was read");
                assert_ne!(found, "panic");
                (found != "clear").then(|| found.to_owned())
            },
        );
        let blocked = |owner| serde_json::to_value(ToolResult::from(refusal(owner))).unwrap();
        let ok = serde_json::to_value(ToolResult::text("ok")).unwrap();
        let invalid = serde_json::to_value(ToolResult::error("no token")).unwrap();
        for (args, expected) in [
            // The display is not read for either of these.
            (json!({"pid": 1}), invalid),
            (json!({"pid": 4242}), blocked("hyprpolkitagent")),
            (
                json!({"pid": 1, "element_token": "1:0", "display": "gcr-prompter"}),
                blocked("gcr-prompter"),
            ),
            (
                json!({"pid": 1, "element_token": "1:0", "display": "panic"}),
                blocked("linux_security_prompt_check_failed"),
            ),
            (
                json!({"pid": 1, "element_token": "1:0", "display": "clear"}),
                ok.clone(),
            ),
            (json!({"pid": 4242, ALLOW_ARG: true}), ok),
        ] {
            let result = guard.invoke(args.clone()).await;
            assert_eq!(serde_json::to_value(result).unwrap(), expected, "{args}");
        }
    }
}
