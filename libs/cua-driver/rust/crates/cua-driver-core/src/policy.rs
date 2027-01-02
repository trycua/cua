// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What the host lets this runtime do.
//!
//! The driver has no permission modes, grants or prompts. A host decides in
//! two ways, and both can only take away:
//!
//! - [`HostPolicy`], a small document fixed at startup. It names the excluded
//!   apps, whose pixels never leave the driver and which never get input, and
//!   switches off whole kinds of input.
//! - [`HostPolicyHook`], asked about every action, including each step of a
//!   batch, after its target is known and before the OS sees it.

mod admission;
mod excluded_apps;
mod hit_test;
mod hook;

pub use excluded_apps::ExcludedAppsPolicy;
pub(crate) use excluded_apps::{excluded_target, Exclusions};
pub use hook::{HostAction, HostDecision, HostElement, HostPolicyHook};

use crate::os::{Refusal, RefusalCode};
use excluded_apps::ExclusionRule;
use serde::Deserialize;
use std::{
    collections::BTreeSet,
    path::Path,
    sync::{Arc, OnceLock},
};

/// The host's policy document, YAML or JSON.
pub const POLICY_FILE_ENV: &str = "CUA_DRIVER_POLICY_FILE";
/// A second document an administrator controls. Both apply.
pub const MANAGED_POLICY_FILE_ENV: &str = "CUA_DRIVER_MANAGED_POLICY_FILE";

/// Settings of the removed permission engine that narrowed the driver. A
/// launcher that still sets one expects protection this build cannot give, so
/// startup refuses instead of running without it.
const RETIRED_LIMITS: [&str; 2] = [
    "CUA_DRIVER_CAPABILITY_MANIFEST_FILE",
    "CUA_DRIVER_DISABLE_UNRESTRICTED",
];
const RETIRED_MODE: &str = "CUA_DRIVER_PERMISSION_MODE";

/// A host's fixed limits. The default limits nothing except input to the
/// operating system's own security prompts.
#[derive(Clone, Debug)]
pub struct HostPolicy {
    /// Input addressed to a display instead of a window.
    pub desktop: bool,
    /// Input that activates a window or moves the real pointer.
    pub foreground: bool,
    /// Attaching to a browser that runs the user's own profile.
    pub existing_browser_profiles: bool,
    /// Input that can answer an OS security or consent prompt. Only for a
    /// disposable machine.
    pub security_prompts: bool,
    /// Scripting another app on macOS when the system would first ask the
    /// user for Automation consent. Without it such a call is refused with
    /// `permission_denied` (reason `automation_consent_required`), and no
    /// prompt shows. Unset, it follows
    /// who owns the permission prompts: no for an app that embeds the driver,
    /// yes for a standalone one. See [`Self::allows_automation_prompts`].
    pub automation_prompts: Option<bool>,
    /// An embedding host must attach its hook before any action runs.
    pub require_hook: bool,
    pub disabled_tools: BTreeSet<String>,
    excluded: Vec<ExclusionRule>,
}

impl Default for HostPolicy {
    fn default() -> Self {
        Self {
            desktop: true,
            foreground: true,
            existing_browser_profiles: true,
            security_prompts: false,
            automation_prompts: None,
            require_hook: false,
            disabled_tools: BTreeSet::new(),
            excluded: Vec::new(),
        }
    }
}

/// The document as written. Every key is optional and unknown keys are errors,
/// so a misspelled or retired limit never passes for no limit.
#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Document {
    desktop: bool,
    foreground: bool,
    existing_browser_profiles: bool,
    security_prompts: bool,
    #[serde(deserialize_with = "stated")]
    automation_prompts: Option<bool>,
    require_hook: bool,
    disabled_tools: BTreeSet<String>,
    #[serde(deserialize_with = "present")]
    excluded_apps: Option<ExcludedAppsPolicy>,
}

/// `excluded_apps: null` is a mistake, not an opt-out.
fn present<'de, D: serde::Deserializer<'de>>(
    input: D,
) -> Result<Option<ExcludedAppsPolicy>, D::Error> {
    ExcludedAppsPolicy::deserialize(input).map(Some)
}

/// So is `automation_prompts: null`.
fn stated<'de, D: serde::Deserializer<'de>>(input: D) -> Result<Option<bool>, D::Error> {
    bool::deserialize(input).map(Some)
}

impl Default for Document {
    fn default() -> Self {
        let HostPolicy {
            desktop,
            foreground,
            existing_browser_profiles,
            security_prompts,
            automation_prompts,
            require_hook,
            disabled_tools,
            ..
        } = HostPolicy::default();
        Self {
            desktop,
            foreground,
            existing_browser_profiles,
            security_prompts,
            automation_prompts,
            require_hook,
            disabled_tools,
            excluded_apps: None,
        }
    }
}

impl HostPolicy {
    pub fn parse(source: &str) -> Result<Self, String> {
        // Parse through a YAML mapping so duplicate keys cannot erase an exclusion.
        let raw: serde_yaml_ng::Value =
            serde_yaml_ng::from_str(source).map_err(|e| e.to_string())?;
        Self::from_value(serde_json::to_value(raw).map_err(|e| e.to_string())?)
    }

    pub fn from_value(raw: serde_json::Value) -> Result<Self, String> {
        if !raw.as_object().is_some_and(|fields| !fields.is_empty()) {
            return Err("expected a nonempty policy document".into());
        }
        let document: Document = serde_json::from_value(raw).map_err(|e| {
            format!(
                "{e}. Tool rules, permission modes and capability manifests were removed: \
                 the host decides with its own policy hook"
            )
        })?;
        let policy = Self {
            desktop: document.desktop,
            foreground: document.foreground,
            existing_browser_profiles: document.existing_browser_profiles,
            security_prompts: document.security_prompts,
            automation_prompts: document.automation_prompts,
            require_hook: document.require_hook,
            disabled_tools: document.disabled_tools,
            excluded: Vec::new(),
        };
        match document.excluded_apps {
            Some(apps) => policy.with_excluded_apps(apps),
            None => Ok(policy),
        }
    }

    /// Both policies hold: every limit of either side applies.
    pub fn intersect(&self, other: &Self) -> Self {
        Self {
            desktop: self.desktop && other.desktop,
            foreground: self.foreground && other.foreground,
            existing_browser_profiles: self.existing_browser_profiles
                && other.existing_browser_profiles,
            security_prompts: self.security_prompts && other.security_prompts,
            automation_prompts: match (self.automation_prompts, other.automation_prompts) {
                (Some(one), Some(two)) => Some(one && two),
                (one, two) => one.or(two),
            },
            require_hook: self.require_hook || other.require_hook,
            disabled_tools: &self.disabled_tools | &other.disabled_tools,
            excluded: [&self.excluded[..], &other.excluded[..]].concat(),
        }
    }

    /// What an unset [`Self::automation_prompts`] means for one runtime, as a
    /// limit to [`intersect`](Self::intersect) with. Apply it when the runtime
    /// is created, so that no session can set it later.
    pub fn automation_default(&self, host_owns_prompts: bool) -> Self {
        let standalone = !host_owns_prompts && !crate::host_owned_runtime();
        Self {
            automation_prompts: self.automation_prompts.or(Some(standalone)),
            ..Self::default()
        }
    }

    pub(crate) fn allows_automation_prompts(&self) -> bool {
        self.automation_prompts
            .unwrap_or_else(|| !crate::host_owned_runtime())
    }

    pub fn allows_tool(&self, name: &str) -> bool {
        !self.disabled_tools.contains(name)
    }

    /// The fixed limits on one action, before its hook.
    pub(crate) fn admit(&self, tool: &str, desktop: bool, foreground: bool) -> Result<(), Refusal> {
        if !self.allows_tool(tool) {
            return Err(denied(format!("The host policy turns off {tool}.")));
        }
        if desktop && !self.desktop {
            return Err(Refusal::new(
                RefusalCode::DesktopModeNotAllowed,
                "The host policy does not allow desktop input. Select an app instead.",
            ));
        }
        // Desktop input always uses the real pointer and keyboard, and has
        // its own switch.
        if foreground && !desktop && !self.foreground {
            return Err(denied(
                "The host policy does not allow foreground input.".to_owned(),
            ));
        }
        Ok(())
    }

    /// What `status` and the daemon report. Holds no app names.
    pub fn status_json() -> serde_json::Value {
        let policy = Self::configured();
        let configured = |key: &str| std::env::var_os(key).is_some();
        serde_json::json!({
            "user_policy_configured": configured(POLICY_FILE_ENV),
            "managed_policy_configured": configured(MANAGED_POLICY_FILE_ENV),
            "policy_valid": policy.is_ok(),
            "policy": policy.ok().map(|policy| serde_json::json!({
                "desktop": policy.desktop,
                "foreground": policy.foreground,
                "existing_browser_profiles": policy.existing_browser_profiles,
                "security_prompts": policy.security_prompts,
                "automation_prompts": policy.allows_automation_prompts(),
                "require_hook": policy.require_hook,
                "disabled_tools": policy.disabled_tools,
                "excludes_apps": !policy.excluded.is_empty(),
            })),
        })
    }

    /// The policy this process was started with. Read once.
    pub fn configured() -> Result<&'static Self, String> {
        static POLICY: OnceLock<Result<HostPolicy, String>> = OnceLock::new();
        POLICY
            .get_or_init(|| {
                retired_limits(|key| std::env::var(key).ok())?;
                [MANAGED_POLICY_FILE_ENV, POLICY_FILE_ENV]
                    .into_iter()
                    .filter_map(std::env::var_os)
                    .try_fold(HostPolicy::default(), |policy, path| {
                        HostPolicy::from_file(Path::new(&path)).map(|file| policy.intersect(&file))
                    })
            })
            .as_ref()
            .map_err(Clone::clone)
    }
}

pub(crate) fn denied(message: String) -> Refusal {
    Refusal::new(RefusalCode::PermissionDenied, message).reason("host_policy")
}

fn retired_limits(get: impl Fn(&str) -> Option<String>) -> Result<(), String> {
    let set = RETIRED_LIMITS
        .into_iter()
        .find(|key| get(key).is_some_and(|value| !value.trim().is_empty()))
        .or_else(|| (get(RETIRED_MODE).as_deref() == Some("bounded")).then_some(RETIRED_MODE));
    set.map_or(Ok(()), |key| {
        Err(format!(
            "{key} is set, but this version of Cua Driver has no permission modes or capability \
             manifests. Unset it, and limit the driver with {POLICY_FILE_ENV} or the host's \
             policy hook"
        ))
    })
}

/// What holds for a call whatever serves it. A custom MCP provider need not
/// use a native session.
pub fn admit_call(tool: &str, args: &serde_json::Value) -> Result<(), String> {
    if !HostPolicy::configured()?.allows_tool(tool) {
        return Err(format!("The host policy turns off {tool}."));
    }
    if args["pid"].as_u64() == Some(std::process::id().into()) {
        return Err("Cua Driver refuses input to its own process".into());
    }
    Ok(())
}

pub(crate) fn exclusion_documents() -> Result<Vec<String>, String> {
    Ok(HostPolicy::configured()?
        .exclusions()
        .map(|rules| rules.document_ids())
        .unwrap_or_default())
}

/// The policy a runtime starts from. A document that cannot be read never
/// means no limits.
pub(crate) fn startup() -> HostPolicy {
    HostPolicy::configured()
        .cloned()
        .unwrap_or_else(|_| HostPolicy {
            desktop: false,
            foreground: false,
            existing_browser_profiles: false,
            require_hook: true,
            ..HostPolicy::default()
        })
}

/// The hook of one runtime. An embedding daemon sets it after construction.
pub(crate) type HookSlot = OnceLock<Arc<dyn HostPolicyHook>>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_document_only_takes_away_and_refuses_what_it_does_not_know() {
        let open = HostPolicy::default();
        assert!(open.desktop && open.foreground && open.existing_browser_profiles);
        assert!(!open.security_prompts);
        let closed = HostPolicy::parse("{desktop: false, disabled_tools: [kill_app]}").unwrap();
        for both in [open.intersect(&closed), closed.intersect(&open)] {
            assert!(!both.desktop && both.foreground);
            assert!(!both.allows_tool("kill_app") && both.allows_tool("click"));
        }
        for retired in [
            "allow: [click]",
            "deny: [click]",
            "default_decision: deny",
            "delivery: background_only",
            "desktop: maybe",
            "{}",
            "",
            "excluded_apps: null",
        ] {
            assert!(HostPolicy::parse(retired).is_err(), "{retired}");
        }
    }

    #[test]
    fn whoever_owns_the_prompts_decides_about_automation_unless_the_policy_says() {
        let parse = |source| HostPolicy::parse(source).unwrap();
        let (on, off) = (
            parse("automation_prompts: true"),
            parse("automation_prompts: false"),
        );
        let unset = HostPolicy::default();
        let settled = |policy: &HostPolicy, host| {
            let policy = policy.intersect(&policy.automation_default(host));
            // A session can only take away from what its runtime allows.
            assert_eq!(policy.intersect(&off).automation_prompts, Some(false));
            let widened = policy.intersect(&on).allows_automation_prompts();
            assert_eq!(widened, policy.allows_automation_prompts());
            widened
        };
        for (policy, standalone, embedded) in [
            (&unset, true, false),
            (&on, true, true),
            (&off, false, false),
            (&unset.intersect(&on), true, true),
            (&on.intersect(&off), false, false),
        ] {
            assert_eq!(settled(policy, false), standalone, "{policy:?}");
            assert_eq!(settled(policy, true), embedded, "{policy:?}");
        }
        assert!(HostPolicy::parse("automation_prompts: null").is_err());
        assert!(HostPolicy::parse("automation_prompts: ask").is_err());
    }

    #[test]
    fn desktop_and_foreground_input_have_separate_switches() {
        let code = |policy: &str, desktop, foreground| {
            let policy = HostPolicy::parse(policy).unwrap();
            let refused = policy.admit("click", desktop, foreground).err()?;
            Some(refused.code().to_owned())
        };
        assert_eq!(
            code("desktop: false", true, true),
            Some("desktop_mode_not_allowed".into())
        );
        assert_eq!(code("desktop: false", false, true), None);
        assert_eq!(
            code("foreground: false", false, true),
            Some("permission_denied".into())
        );
        assert_eq!(code("foreground: false", true, true), None);
        assert_eq!(code("foreground: false", false, false), None);
    }

    /// Ignoring one of these would quietly run a narrowed driver wide open.
    #[test]
    fn a_retired_limit_stops_startup_and_a_retired_freedom_does_not() {
        let with = |key: &'static str, value: &'static str| {
            retired_limits(move |name| (name == key).then(|| value.to_owned()))
        };
        assert!(with("CUA_DRIVER_CAPABILITY_MANIFEST_FILE", "/m.yaml").is_err());
        assert!(with("CUA_DRIVER_PERMISSION_MODE", "bounded").is_err());
        assert!(with("CUA_DRIVER_DISABLE_UNRESTRICTED", "1").is_err());
        assert!(with("CUA_DRIVER_PERMISSION_MODE", "standard").is_ok());
        assert!(with("CUA_DRIVER_PERMISSION_MODE", "unrestricted").is_ok());
        assert!(with("CUA_DRIVER_CAPABILITY_MANIFEST_FILE", "").is_ok());
    }
}
