// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::*;
use serde::{Deserialize, Serialize};
use std::{path::Path, sync::OnceLock};
pub const PERMISSION_MODE_ENV: &str = "CUA_DRIVER_PERMISSION_MODE";
pub const DANGEROUS_BYPASS_ENV: &str = "CUA_DRIVER_DANGEROUSLY_BYPASS_APPROVALS";
pub const DISABLE_UNRESTRICTED_ENV: &str = "CUA_DRIVER_DISABLE_UNRESTRICTED";
pub const CAPABILITY_MANIFEST_FILE_ENV: &str = "CUA_DRIVER_CAPABILITY_MANIFEST_FILE";
pub const CAPABILITY_MANIFEST_APPROVED_ENV: &str = "CUA_DRIVER_CAPABILITY_MANIFEST_APPROVED";
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionMode {
    Standard,
    Bounded,
    Unrestricted,
}

impl PermissionMode {
    /// Compile the startup mode once. The mode contributes native predicates
    /// without granting a tool the other documents would refuse. A browser
    /// Ask can already be satisfied by the operator's verified product grant.
    pub(crate) fn policy(self) -> &'static Policy {
        static MODES: OnceLock<[Policy; 3]> = OnceLock::new();
        let [standard, bounded, unrestricted] = MODES.get_or_init(|| {
            let mut foreign = Rule::new("kill_app", Decision::Deny);
            foreign.when.native = Some(|facts| !facts.launched);
            let mut unidentified = Rule::new("kill_app", Decision::Deny);
            unidentified.when.native =
                Some(|facts| facts.process.is_none_or(|p| p.start_time.is_none()));
            let mut existing = Rule::new("browser_prepare", Decision::Ask);
            existing.when.native = Some(|facts| facts.existing_profile);
            let compile = |mut rules: Vec<Rule>| {
                rules.push(Rule::new("*", Decision::Allow));
                Policy {
                    rules,
                    ..Policy::default()
                }
            };
            [
                compile(vec![foreign, existing]),
                compile(vec![unidentified]),
                compile(vec![]),
            ]
        });
        match self {
            Self::Standard => standard,
            Self::Bounded => bounded,
            Self::Unrestricted => unrestricted,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::Bounded => "bounded",
            Self::Unrestricted => "unrestricted",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PermissionModeError {
    #[error("unknown permission mode '{0}'; expected standard, bounded, or unrestricted")]
    Unknown(String),
    #[error(
        "permission mode unrestricted requires --dangerously-bypass-approvals at trusted daemon startup"
    )]
    MissingDangerAcknowledgement,
    #[error("--dangerously-bypass-approvals cannot be combined with a non-unrestricted --permission-mode")]
    UnexpectedDangerAcknowledgement,
    #[error(
        "permission mode bounded requires --capability-manifest <path> at trusted daemon startup"
    )]
    MissingCapabilityManifest,
    #[error("a configured capability manifest requires --approve-capability-manifest at trusted daemon startup")]
    MissingCapabilityManifestApproval,
    #[error("--approve-capability-manifest requires --capability-manifest <path>")]
    UnexpectedCapabilityManifest,
    #[error("permission mode unrestricted is disabled by managed startup configuration")]
    UnrestrictedDisabled,
}

fn parse_permission_mode(
    configured: Option<&str>,
    dangerous_bypass: bool,
) -> Result<PermissionMode, PermissionModeError> {
    let mode = match configured.unwrap_or("standard") {
        "standard" => PermissionMode::Standard,
        "bounded" => PermissionMode::Bounded,
        "unrestricted" | "yolo" => PermissionMode::Unrestricted,
        other => return Err(PermissionModeError::Unknown(other.to_owned())),
    };
    match (mode, dangerous_bypass) {
        (PermissionMode::Unrestricted, false) => {
            Err(PermissionModeError::MissingDangerAcknowledgement)
        }
        (PermissionMode::Standard | PermissionMode::Bounded, true) => {
            Err(PermissionModeError::UnexpectedDangerAcknowledgement)
        }
        _ => Ok(mode),
    }
}

pub(crate) fn env_flag(name: &str) -> bool {
    std::env::var(name).is_ok_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

/// The configured permission mode, and whether the launcher chose one.
pub(crate) fn configured_mode() -> (bool, Result<PermissionMode, String>) {
    let configured = std::env::var_os(PERMISSION_MODE_ENV);
    let mode = parse_permission_mode(
        configured.as_deref().and_then(std::ffi::OsStr::to_str),
        env_flag(DANGEROUS_BYPASS_ENV),
    );
    (
        configured.is_some(),
        mode.map_err(|error| error.to_string()),
    )
}

pub const POLICY_FILE_ENV: &str = "CUA_DRIVER_POLICY_FILE";
pub const MANAGED_POLICY_FILE_ENV: &str = "CUA_DRIVER_MANAGED_POLICY_FILE";
type Layer = Result<Option<Arc<Restrictions>>, String>;
fn load_policy(key: &str) -> Layer {
    std::env::var_os(key)
        .map(|path| Restrictions::from_policy_file(Path::new(&path)).map(Arc::new))
        .transpose()
}
pub(crate) fn user_floor() -> &'static Arc<UserFloor> {
    static USER: OnceLock<Arc<UserFloor>> = OnceLock::new();
    USER.get_or_init(|| {
        Arc::new(
            std::env::var_os(POLICY_FILE_ENV)
                .map(UserFloor::at)
                .unwrap_or_default(),
        )
    })
}

/// Refresh the machine-owned file before a daemon preflight. Clients cannot
/// supply a path or a replacement floor.
pub async fn refresh_user_policy() {
    user_floor().refresh().await;
}

pub fn configured_policy() -> Layer {
    user_floor().configured()
}
pub fn configured_managed_policy() -> Layer {
    static L: OnceLock<Layer> = OnceLock::new();
    L.get_or_init(|| load_policy(MANAGED_POLICY_FILE_ENV))
        .clone()
}
pub fn configured_permission_mode() -> Result<PermissionMode, String> {
    static MODE: OnceLock<Result<PermissionMode, String>> = OnceLock::new();
    MODE.get_or_init(|| {
        let m = configured_mode().1?;
        if m == PermissionMode::Unrestricted && env_flag(DISABLE_UNRESTRICTED_ENV) {
            return Err(PermissionModeError::UnrestrictedDisabled.to_string());
        }
        Ok(m)
    })
    .clone()
}
pub fn load_manifest(path: &Path) -> Result<Restrictions, String> {
    Restrictions::from_manifest_file(path)
}
pub fn configured_capability_manifest() -> Layer {
    static M: OnceLock<Layer> = OnceLock::new();
    M.get_or_init(|| {
        let path = std::env::var_os(CAPABILITY_MANIFEST_FILE_ENV);
        let approved = env_flag(CAPABILITY_MANIFEST_APPROVED_ENV);
        match (path, approved) {
            (Some(path), true) => load_manifest(Path::new(&path)).map(Arc::new).map(Some),
            (None, false) => Ok(None),
            (Some(_), false) => {
                Err(PermissionModeError::MissingCapabilityManifestApproval.to_string())
            }
            (None, true) => Err(PermissionModeError::UnexpectedCapabilityManifest.to_string()),
        }
    })
    .clone()
}
pub fn validate_configured_policy() -> anyhow::Result<()> {
    base_policy().map(|_| ()).map_err(anyhow::Error::msg)
}
fn base_policy() -> Result<Restrictions, String> {
    Ok([configured_managed_policy()?, configured_policy()?]
        .into_iter()
        .flatten()
        .fold(Restrictions::default(), |base, layer| {
            base.intersect(&layer)
        }))
}
pub(crate) fn exclusion_documents() -> Result<Vec<String>, String> {
    Ok(base_policy()?
        .exclusions()
        .map(|rules| rules.document_ids())
        .unwrap_or_default())
}

pub(crate) fn managed_floor() -> Result<Restrictions, String> {
    let mode = configured_permission_mode()?;
    let manifest = configured_capability_manifest()?;
    if manifest.is_none() && mode == PermissionMode::Bounded {
        return Err(PermissionModeError::MissingCapabilityManifest.to_string());
    }
    let base = configured_managed_policy()?
        .as_deref()
        .cloned()
        .unwrap_or_default();
    if let Some(m) = manifest {
        m.validate_for_mode(mode)?;
        Ok(base.intersect(&m))
    } else {
        Ok(base)
    }
}
pub fn configured_restrictions() -> Result<Restrictions, String> {
    let managed = managed_floor()?;
    Ok(match configured_policy()? {
        Some(user) => managed.intersect(&user),
        None => managed,
    })
}
pub fn validate_startup_authorization() -> anyhow::Result<()> {
    configured_restrictions().map_err(anyhow::Error::msg)?;
    Ok(())
}
pub fn check_policy(tool: &str, args: &Value) -> Result<(), String> {
    // A custom MCP provider need not use the native session pipeline.
    // Apply the built-in catalog even when no policy files are configured.
    base_policy()?
        .check(tool, args, &Evidence::default())
        .map(|_| ())
}
pub fn authorize_tool_call(tool: &str, args: &Value) -> Result<(), String> {
    check_policy(tool, args)?;
    if args["pid"].as_u64() == Some(std::process::id() as u64) {
        return Err(
            "Cua Driver refuses operations that target its own authorization process".into(),
        );
    }
    Ok(())
}
pub fn now_unix_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}
pub(crate) fn parse_duration(raw: &str) -> Result<Duration, String> {
    let value = raw.trim();
    let unit = value.chars().last().ok_or("empty duration")?;
    let scale = match unit {
        'h' => 3600,
        'm' => 60,
        's' => 1,
        _ => return Err("expected s, m, or h".into()),
    };
    let n = value[..value.len() - 1]
        .parse::<u64>()
        .map_err(|_| "invalid duration")?;
    Ok(Duration::from_secs(n.saturating_mul(scale)))
}
pub fn status_json() -> Value {
    status_json_with_provider(None)
}
pub fn status_json_with_provider(host: Option<&str>) -> Value {
    let mode = configured_permission_mode();
    let manifest = configured_capability_manifest();
    let adapters = crate::wire::enforcement_adapter_inventory_json();
    let by_state = |state: &str| {
        adapters
            .as_array()
            .into_iter()
            .flatten()
            .filter(|a| a["state"] == state)
            .map(|a| a["id"].clone())
            .collect::<Vec<_>>()
    };
    let active = by_state("active");
    let metadata = by_state("metadata_only");
    let mut status = serde_json::json!({
    "active_risk_enforcement":active,"effective_active_risk_enforcement":active,
    "metadata_only_risk_enforcement":metadata,"effective_metadata_only_risk_enforcement":metadata,
    "not_exposed_risk_enforcement":by_state("not_exposed"),
    "session_mode_delegation_ready":false,"session_mode_delegation_enabled":false,
    "session_mode_delegation_blocker":"authenticated_action_connection_required",
    "effective_session_mode_source":"process","daemon_authorization_ceiling":{"allowed_modes":mode.as_ref().ok().into_iter().collect::<Vec<_>>()},
    "permission_mode":mode.as_ref().ok(),"permission_mode_valid":mode.is_ok(),
    "permission_mode_source":if std::env::var_os(PERMISSION_MODE_ENV).is_some(){"trusted_startup_configuration"}else{"built_in_default"},
    "unrestricted_disabled_by_admin":env_flag(DISABLE_UNRESTRICTED_ENV),
    "launch_grants":active_launch_grants(),"active_grants":active_grants(),
    "authorization_host":host,"authorization_host_assurance":if host.is_some(){"host_provided"}else{"unavailable"},
    "capability_manifest_configured":!matches!(manifest,Ok(None)),
    "capability_manifest_approved_at_startup":env_flag(CAPABILITY_MANIFEST_APPROVED_ENV),
    "capability_manifest_valid":manifest.is_ok(),
    "capability_manifest":manifest.ok().flatten().and_then(|r|r.manifests().next().map(|m|m.status(&r))),
    "enforcement_adapters":adapters,"risk_metadata_version":"1",
    });
    for (key, layer) in [
        ("user", configured_policy()),
        ("managed", configured_managed_policy()),
    ] {
        status[format!("{key}_policy_configured")] = (!matches!(layer, Ok(None))).into();
        status[format!("{key}_policy_active")] = matches!(layer, Ok(Some(_))).into();
        status[format!("{key}_policy_valid")] = layer.is_ok().into();
    }
    status
}
