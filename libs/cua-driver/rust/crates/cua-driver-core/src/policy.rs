// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Optional permission-policy enforcement for MCP tool calls.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use anyhow::Context;
use anyhow::{bail, Result};
use serde_json::Value;
use sha2::{Digest, Sha256};

pub const POLICY_FILE_ENV: &str = "CUA_DRIVER_POLICY_FILE";
pub const MANAGED_POLICY_FILE_ENV: &str = "CUA_DRIVER_MANAGED_POLICY_FILE";
#[cfg(feature = "rego")]
const REGO_ALLOW_RULE: &str = "data.cua.policy.allow";

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "outcome", content = "reason", rename_all = "lowercase")]
pub enum PolicyDecision {
    Allow,
    Deny(String),
    Error(String),
}

/// Metadata summary returned when validating a policy file or Rego directory.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct PolicySummary {
    pub path: String,
    pub format: String,
    pub sha256: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_tools: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_rules: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deny_tools: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deny_rules: Option<usize>,
}

/// Evaluation outcome for a single policy layer (`managed` or `user`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct PolicyLayerResult {
    pub layer: String,
    pub summary: PolicySummary,
    pub decision: PolicyDecision,
    pub allowed: bool,
}

/// Offline evaluation report across one or more policy layers.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct PolicyCheckReport {
    pub tool: String,
    pub decision: PolicyDecision,
    pub allowed: bool,
    pub layer_results: Vec<PolicyLayerResult>,
}

#[derive(Debug, Clone)]
pub enum PolicyEngine {
    #[cfg(feature = "yaml")]
    Yaml(YamlPolicy),
    #[cfg(feature = "rego")]
    Rego(Box<RegoPolicy>),
    #[cfg(not(any(feature = "yaml", feature = "rego")))]
    Disabled,
}

impl PolicyEngine {
    /// Load an explicitly configured policy file or Rego policy directory.
    ///
    /// Callers represent an *unset* policy as `None` before invoking this
    /// function. Once a path is supplied, a missing path is a configuration
    /// error rather than an implicit request to disable enforcement.
    pub fn load(path: &Path) -> Result<Option<Self>> {
        if !path.exists() {
            bail!(
                "configured permission policy path does not exist: {}",
                path.display()
            );
        }

        if path.is_dir() {
            #[cfg(feature = "rego")]
            {
                return Ok(Some(Self::Rego(Box::new(RegoPolicy::load_directory(
                    path,
                )?))));
            }
            #[cfg(not(feature = "rego"))]
            bail!("Rego policy support is not enabled");
        }

        let extension = path
            .extension()
            .and_then(|extension| extension.to_str())
            .map(str::to_ascii_lowercase)
            .ok_or_else(|| {
                anyhow::anyhow!("policy file has no supported extension: {}", path.display())
            })?;

        match extension.as_str() {
            "yaml" | "yml" => {
                #[cfg(feature = "yaml")]
                {
                    Ok(Some(Self::Yaml(YamlPolicy::load(path)?)))
                }
                #[cfg(not(feature = "yaml"))]
                bail!("YAML policy support is not enabled")
            }
            "rego" => {
                #[cfg(feature = "rego")]
                {
                    Ok(Some(Self::Rego(Box::new(RegoPolicy::load_files(&[
                        path.to_path_buf()
                    ])?))))
                }
                #[cfg(not(feature = "rego"))]
                bail!("Rego policy support is not enabled")
            }
            _ => bail!(
                "unsupported policy format for {}; expected .yaml, .yml, .rego, or a directory",
                path.display()
            ),
        }
    }

    pub fn evaluate(&self, tool: &str, args: &Value) -> PolicyDecision {
        let tool = canonical_tool_name(tool);
        let mut sanitized_args = args.clone();
        crate::tool_args::sanitize_reserved_args(&mut sanitized_args);
        let args = &sanitized_args;

        #[cfg(not(any(feature = "yaml", feature = "rego")))]
        let _ = (tool, args);
        match self {
            #[cfg(feature = "yaml")]
            Self::Yaml(policy) => policy.evaluate(tool, args),
            #[cfg(feature = "rego")]
            Self::Rego(policy) => policy.evaluate(tool, args),
            #[cfg(not(any(feature = "yaml", feature = "rego")))]
            Self::Disabled => PolicyDecision::Error("policy support is not enabled".to_owned()),
        }
    }

    /// Returns `true` when the tool should appear in `tools/list`.
    ///
    /// For YAML policies a tool is potentially listable when it is not
    /// explicitly denied and has at least one allow path (unconditional or
    /// rule-constrained).  For Rego, the policy is evaluated with empty
    /// arguments as an approximation; Rego rules can implement their own
    /// "no-args" sentinel if finer control is needed.
    pub fn is_potentially_listable(&self, tool: &str) -> bool {
        let tool = canonical_tool_name(tool);
        #[cfg(not(any(feature = "yaml", feature = "rego")))]
        let _ = tool;
        match self {
            #[cfg(feature = "yaml")]
            Self::Yaml(policy) => policy.is_potentially_listable(tool),
            #[cfg(feature = "rego")]
            Self::Rego(policy) => {
                let empty_args = Value::Object(serde_json::Map::new());
                matches!(policy.evaluate(tool, &empty_args), PolicyDecision::Allow)
            }
            #[cfg(not(any(feature = "yaml", feature = "rego")))]
            Self::Disabled => false,
        }
    }

    fn summary(&self, path: &Path, sha256: String) -> PolicySummary {
        match self {
            #[cfg(feature = "yaml")]
            Self::Yaml(policy) => PolicySummary {
                path: path.display().to_string(),
                format: "yaml".to_owned(),
                sha256,
                allow_tools: Some(policy.allowed_tools.len()),
                allow_rules: Some(policy.rules.len()),
                deny_tools: Some(policy.denied_tools.len()),
                deny_rules: Some(policy.deny_rules.len()),
            },
            #[cfg(feature = "rego")]
            Self::Rego(_) => PolicySummary {
                path: path.display().to_string(),
                format: "rego".to_owned(),
                sha256,
                allow_tools: None,
                allow_rules: None,
                deny_tools: None,
                deny_rules: None,
            },
            #[cfg(not(any(feature = "yaml", feature = "rego")))]
            Self::Disabled => PolicySummary {
                path: path.display().to_string(),
                format: "disabled".to_owned(),
                sha256,
                allow_tools: None,
                allow_rules: None,
                deny_tools: None,
                deny_rules: None,
            },
        }
    }
}

fn canonical_tool_name(tool: &str) -> &str {
    match tool {
        "type_text_chars" => "type_text",
        other => crate::tool::renamed_tool(other).unwrap_or(other),
    }
}

#[derive(Debug, Clone)]
struct ConfiguredPolicyLayer {
    engine: PolicyEngine,
    sha256: String,
}

static CONFIGURED_POLICY: OnceLock<Result<Option<ConfiguredPolicyLayer>, String>> = OnceLock::new();
static CONFIGURED_MANAGED_POLICY: OnceLock<Result<Option<ConfiguredPolicyLayer>, String>> =
    OnceLock::new();

fn policy_files(path: &Path) -> Result<Vec<PathBuf>> {
    if path.is_file() {
        return Ok(vec![path.to_path_buf()]);
    }
    let mut files = Vec::new();
    for entry in std::fs::read_dir(path)
        .with_context(|| format!("failed to read policy directory {}", path.display()))?
    {
        let entry = entry.with_context(|| {
            format!(
                "failed to read an entry in policy directory {}",
                path.display()
            )
        })?;
        let entry_path = entry.path();
        if entry_path.is_file()
            && entry_path
                .extension()
                .and_then(|extension| extension.to_str())
                .is_some_and(|extension| extension.eq_ignore_ascii_case("rego"))
        {
            files.push(entry_path);
        }
    }
    files.sort();
    Ok(files)
}

fn policy_sha256(path: &Path) -> Result<String> {
    let files = policy_files(path)?;
    let mut digest = Sha256::new();
    digest.update(b"cua-driver-policy-v1\0");
    for file in files {
        let name = file
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or("policy");
        let bytes = std::fs::read(&file)
            .with_context(|| format!("failed to hash policy {}", file.display()))?;
        digest.update((name.len() as u64).to_be_bytes());
        digest.update(name.as_bytes());
        digest.update((bytes.len() as u64).to_be_bytes());
        digest.update(bytes);
    }
    Ok(format!("{:x}", digest.finalize()))
}

fn load_policy_layer_from_path(path: &Path) -> Result<ConfiguredPolicyLayer> {
    if !path.exists() {
        bail!(
            "configured permission policy path does not exist: {}",
            path.display()
        );
    }
    let hash_before_load = policy_sha256(path)?;
    let Some(engine) = PolicyEngine::load(path)? else {
        bail!(
            "configured permission policy path did not produce a policy engine: {}",
            path.display()
        );
    };
    let sha256 = policy_sha256(path)?;
    if hash_before_load != sha256 {
        bail!(
            "configured permission policy changed while it was being loaded: {}",
            path.display()
        );
    }
    Ok(ConfiguredPolicyLayer { engine, sha256 })
}

fn load_configured_layer(env_name: &str) -> Result<Option<ConfiguredPolicyLayer>, String> {
    let Some(path_os) = std::env::var_os(env_name) else {
        return Ok(None);
    };
    let path = Path::new(&path_os);
    load_policy_layer_from_path(path)
        .map(Some)
        .map_err(|error| format!("{error:#}"))
}

/// Validate a YAML or Rego policy path without mutating process-global state.
pub fn validate_policy_path(path: &Path) -> Result<PolicySummary> {
    let layer = load_policy_layer_from_path(path)?;
    Ok(layer.engine.summary(path, layer.sha256))
}

/// Load and evaluate one or two policy layers offline without mutating
/// process-global `OnceLock` state. Managed and user layers are intersected
/// in the exact same order as [`authorize_tool_call`].
pub fn evaluate_policy_paths(
    managed: Option<&Path>,
    user: Option<&Path>,
    tool: &str,
    args: &Value,
) -> Result<PolicyCheckReport> {
    if managed.is_none() && user.is_none() {
        bail!("at least one policy path must be provided");
    }

    let mut loaded = Vec::with_capacity(2);
    if let Some(path) = managed {
        let layer = load_policy_layer_from_path(path).context("managed policy")?;
        loaded.push(("managed", path, layer));
    }
    if let Some(path) = user {
        let layer = load_policy_layer_from_path(path).context("user policy")?;
        loaded.push(("user", path, layer));
    }

    let multiple_layers = loaded.len() > 1;
    let mut layer_results = Vec::with_capacity(loaded.len());
    let mut effective_decision = PolicyDecision::Allow;

    for (layer_name, path, layer) in loaded {
        let decision = layer.engine.evaluate(tool, args);
        let allowed = matches!(decision, PolicyDecision::Allow);
        if matches!(effective_decision, PolicyDecision::Allow) && !allowed {
            effective_decision = match &decision {
                PolicyDecision::Allow => PolicyDecision::Allow,
                PolicyDecision::Deny(reason) => {
                    if multiple_layers {
                        PolicyDecision::Deny(format!("{layer_name} policy: {reason}"))
                    } else {
                        PolicyDecision::Deny(reason.clone())
                    }
                }
                PolicyDecision::Error(message) => {
                    if multiple_layers {
                        PolicyDecision::Error(format!("{layer_name} policy: {message}"))
                    } else {
                        PolicyDecision::Error(message.clone())
                    }
                }
            };
        }
        let summary = layer.engine.summary(path, layer.sha256);
        layer_results.push(PolicyLayerResult {
            layer: layer_name.to_owned(),
            summary,
            decision,
            allowed,
        });
    }

    let allowed = matches!(effective_decision, PolicyDecision::Allow);
    Ok(PolicyCheckReport {
        tool: canonical_tool_name(tool).to_owned(),
        decision: effective_decision,
        allowed,
        layer_results,
    })
}

/// Return the process-wide policy configured through [`POLICY_FILE_ENV`].
/// The file is loaded once so stdio and HTTP requests use the same immutable
/// policy snapshot for the lifetime of the driver process.
pub fn configured_policy() -> Result<Option<&'static PolicyEngine>, String> {
    match CONFIGURED_POLICY.get_or_init(|| load_configured_layer(POLICY_FILE_ENV)) {
        Ok(policy) => Ok(policy.as_ref().map(|layer| &layer.engine)),
        Err(error) => Err(error.clone()),
    }
}

/// Return the immutable administrator-owned ceiling. A user policy is always
/// intersected with this layer and can never widen it.
pub fn configured_managed_policy() -> Result<Option<&'static PolicyEngine>, String> {
    match CONFIGURED_MANAGED_POLICY.get_or_init(|| load_configured_layer(MANAGED_POLICY_FILE_ENV)) {
        Ok(policy) => Ok(policy.as_ref().map(|layer| &layer.engine)),
        Err(error) => Err(error.clone()),
    }
}

fn layer_sha256(
    layer: &'static OnceLock<Result<Option<ConfiguredPolicyLayer>, String>>,
    env_name: &str,
) -> Result<Option<String>, String> {
    match layer.get_or_init(|| load_configured_layer(env_name)) {
        Ok(policy) => Ok(policy.as_ref().map(|configured| configured.sha256.clone())),
        Err(error) => Err(error.clone()),
    }
}

pub fn user_policy_sha256() -> Result<Option<String>, String> {
    layer_sha256(&CONFIGURED_POLICY, POLICY_FILE_ENV)
}

pub fn managed_policy_sha256() -> Result<Option<String>, String> {
    layer_sha256(&CONFIGURED_MANAGED_POLICY, MANAGED_POLICY_FILE_ENV)
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AuthorizationError {
    #[error("Permission denied: {0}")]
    Denied(String),
    #[error("Policy evaluation error: {0}")]
    Evaluation(String),
    #[error("Policy loading error: {0}")]
    Loading(String),
}

fn authorize_policy_layers<'a>(
    tool: &str,
    args: &Value,
    layers: impl IntoIterator<Item = (&'a str, &'a PolicyEngine)>,
) -> Result<(), AuthorizationError> {
    for (name, policy) in layers {
        match policy.evaluate(tool, args) {
            PolicyDecision::Allow => {}
            PolicyDecision::Deny(reason) => {
                return Err(AuthorizationError::Denied(format!(
                    "{name} policy: {reason}"
                )))
            }
            PolicyDecision::Error(message) => {
                return Err(AuthorizationError::Evaluation(format!(
                    "{name} policy: {message}"
                )))
            }
        }
    }
    Ok(())
}

/// Canonical process-wide capability-policy decision for one tool call.
///
/// Every daemon dispatch path must call this function immediately before
/// registry lookup/invocation. A proxy may also call it as an early denial,
/// but the daemon remains authoritative.
pub fn authorize_tool_call(tool: &str, args: &Value) -> Result<(), AuthorizationError> {
    let managed = configured_managed_policy()
        .map_err(|message| AuthorizationError::Loading(format!("managed policy: {message}")))?;
    let user = configured_policy()
        .map_err(|message| AuthorizationError::Loading(format!("user policy: {message}")))?;
    let mut layers = Vec::with_capacity(2);
    if let Some(policy) = managed {
        layers.push(("managed", policy));
    }
    if let Some(policy) = user {
        layers.push(("user", policy));
    }
    authorize_policy_layers(tool, args, layers)
}

/// Returns `true` when the tool should be advertised in `tools/list`.
///
/// Unlike [`authorize_tool_call`], this does not require a full argument set:
/// it checks only whether the tool has any potential allow path (is not
/// unconditionally denied).  Tools that are conditionally allowed via
/// `allow.rules` are still listed so that callers can attempt a constrained
/// invocation.  When no policy is configured, all tools are listable.
///
/// A policy layer that failed to load lists nothing, so `tools/list` never
/// advertises tools that [`authorize_tool_call`] will refuse.
/// [`validate_configured_policy`] normally stops startup before this point.
pub fn is_tool_listable(tool: &str) -> bool {
    tool_listable_in(tool, [configured_managed_policy(), configured_policy()])
}

fn tool_listable_in(tool: &str, layers: [Result<Option<&PolicyEngine>, String>; 2]) -> bool {
    for layer in layers {
        match layer {
            Ok(Some(policy)) if !policy.is_potentially_listable(tool) => return false,
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(%error, "permission policy failed to load; listing no tools");
                return false;
            }
        }
    }
    true
}

/// Eagerly validate the immutable process policy before any action endpoint is
/// exposed. This prevents a configured typo from producing a listening daemon
/// that only discovers the error after clients begin issuing calls.
pub fn validate_configured_policy() -> Result<(), AuthorizationError> {
    configured_managed_policy()
        .map_err(|message| AuthorizationError::Loading(format!("managed policy: {message}")))?;
    configured_policy()
        .map_err(|message| AuthorizationError::Loading(format!("user policy: {message}")))?;
    Ok(())
}

#[cfg(feature = "yaml")]
#[derive(Debug, Clone)]
pub struct YamlPolicy {
    allowed_tools: Vec<String>,
    rules: Vec<YamlRule>,
    denied_tools: Vec<String>,
    deny_rules: Vec<YamlRule>,
}

#[cfg(feature = "yaml")]
impl YamlPolicy {
    fn load(path: &Path) -> Result<Self> {
        let source = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read YAML policy {}", path.display()))?;
        Self::from_str(&source)
            .with_context(|| format!("failed to parse YAML policy {}", path.display()))
    }

    fn from_str(source: &str) -> Result<Self> {
        let document: RawYamlPolicy = serde_yaml_ng::from_str(source)?;
        let (allowed_tools, raw_allow_rules) = document.allow.into_parts();
        let (denied_tools, raw_deny_rules) = document.deny.into_parts();
        for tool in allowed_tools.iter().chain(&denied_tools) {
            if tool.trim().is_empty() {
                bail!("YAML tool lists cannot contain an empty tool name");
            }
        }
        let rules = raw_allow_rules
            .into_iter()
            .map(|rule| YamlRule::compile(rule, RuleKind::Allow))
            .collect::<Result<Vec<_>>>()?;
        let deny_rules = raw_deny_rules
            .into_iter()
            .map(|rule| YamlRule::compile(rule, RuleKind::Deny))
            .collect::<Result<Vec<_>>>()?;
        Ok(Self {
            allowed_tools,
            rules,
            denied_tools,
            deny_rules,
        })
    }

    fn evaluate(&self, tool: &str, args: &Value) -> PolicyDecision {
        if self.denied_tools.iter().any(|denied| denied == tool) {
            return PolicyDecision::Deny(format!("tool '{tool}' is explicitly denied"));
        }
        for rule in self.deny_rules.iter().filter(|rule| rule.tool == tool) {
            if rule.matches(args).is_ok() {
                return PolicyDecision::Deny(
                    rule.reason
                        .clone()
                        .unwrap_or_else(|| format!("tool '{tool}' matched a YAML deny rule")),
                );
            }
        }
        if self.allowed_tools.iter().any(|allowed| allowed == tool) {
            return PolicyDecision::Allow;
        }

        let matching_rules: Vec<&YamlRule> =
            self.rules.iter().filter(|rule| rule.tool == tool).collect();
        if matching_rules.is_empty() {
            return PolicyDecision::Deny(format!(
                "tool '{tool}' is not allowed by the YAML policy"
            ));
        }

        let mut failures = Vec::new();
        for rule in matching_rules {
            match rule.matches(args) {
                Ok(()) => return PolicyDecision::Allow,
                Err(reason) => failures.push(reason),
            }
        }
        PolicyDecision::Deny(format!(
            "tool '{tool}' argument constraints were not satisfied: {}",
            failures.join("; ")
        ))
    }

    /// Returns `true` when the tool is not explicitly denied and has at least
    /// one potential allow path (an unconditional entry in `allow.tools` or an
    /// entry in `allow.rules`).  This is the correct predicate for advertising
    /// a tool in `tools/list`: the tool may be conditionally allowed, so we
    /// must not hide it just because a call with empty arguments would be
    /// denied by unsatisfied constraints.
    fn is_potentially_listable(&self, tool: &str) -> bool {
        if self.denied_tools.iter().any(|denied| denied == tool) {
            return false;
        }
        self.allowed_tools.iter().any(|allowed| allowed == tool)
            || self.rules.iter().any(|rule| rule.tool == tool)
    }
}

#[cfg(feature = "yaml")]
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RawYamlPolicy {
    #[serde(default)]
    allow: RawAllow,
    #[serde(default)]
    deny: RawDeny,
}

#[cfg(feature = "yaml")]
#[derive(Debug, serde::Deserialize)]
#[serde(untagged)]
enum RawAllow {
    Detailed(RawAllowDetailed),
    Entries(Vec<RawPolicyEntry>),
}

#[cfg(feature = "yaml")]
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RawAllowDetailed {
    #[serde(default)]
    tools: Vec<String>,
    #[serde(default)]
    rules: Vec<RawYamlRule>,
}

#[cfg(feature = "yaml")]
impl Default for RawAllow {
    fn default() -> Self {
        Self::Detailed(RawAllowDetailed {
            tools: Vec::new(),
            rules: Vec::new(),
        })
    }
}

#[cfg(feature = "yaml")]
impl RawAllow {
    fn into_parts(self) -> (Vec<String>, Vec<RawYamlRule>) {
        match self {
            Self::Detailed(section) => (section.tools, section.rules),
            Self::Entries(entries) => split_policy_entries(entries),
        }
    }
}

#[cfg(feature = "yaml")]
#[derive(Debug, serde::Deserialize)]
#[serde(untagged)]
enum RawPolicyEntry {
    Tool(String),
    Rule(RawYamlRule),
}

#[cfg(feature = "yaml")]
fn split_policy_entries(entries: Vec<RawPolicyEntry>) -> (Vec<String>, Vec<RawYamlRule>) {
    let mut tools = Vec::new();
    let mut rules = Vec::new();
    for entry in entries {
        match entry {
            RawPolicyEntry::Tool(tool) => tools.push(tool),
            RawPolicyEntry::Rule(rule) => rules.push(rule),
        }
    }
    (tools, rules)
}

#[cfg(feature = "yaml")]
#[derive(Debug, serde::Deserialize)]
#[serde(untagged)]
enum RawDeny {
    Detailed(RawDenyDetailed),
    Entries(Vec<RawPolicyEntry>),
}

#[cfg(feature = "yaml")]
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RawDenyDetailed {
    #[serde(default)]
    tools: Vec<String>,
    #[serde(default)]
    rules: Vec<RawYamlRule>,
}

#[cfg(feature = "yaml")]
impl Default for RawDeny {
    fn default() -> Self {
        Self::Detailed(RawDenyDetailed {
            tools: Vec::new(),
            rules: Vec::new(),
        })
    }
}

#[cfg(feature = "yaml")]
impl RawDeny {
    fn into_parts(self) -> (Vec<String>, Vec<RawYamlRule>) {
        match self {
            Self::Detailed(section) => (section.tools, section.rules),
            Self::Entries(entries) => split_policy_entries(entries),
        }
    }
}

#[cfg(feature = "yaml")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RuleKind {
    Allow,
    Deny,
}

#[cfg(feature = "yaml")]
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RawYamlRule {
    tool: String,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    constraints: std::collections::BTreeMap<String, RawConstraint>,
}

#[cfg(feature = "yaml")]
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConstraint {
    #[serde(default)]
    optional: bool,
    min: Option<f64>,
    max: Option<f64>,
    max_length: Option<usize>,
    pattern: Option<String>,
    allowed: Option<Vec<Value>>,
    items: Option<Box<RawConstraint>>,
}

#[cfg(feature = "yaml")]
#[derive(Debug, Clone)]
struct YamlRule {
    tool: String,
    reason: Option<String>,
    constraints: std::collections::BTreeMap<String, Constraint>,
}

#[cfg(feature = "yaml")]
impl YamlRule {
    fn compile(raw: RawYamlRule, kind: RuleKind) -> Result<Self> {
        let label = match kind {
            RuleKind::Allow => "allow",
            RuleKind::Deny => "deny",
        };
        if raw.tool.trim().is_empty() {
            bail!("YAML {label} rule has an empty tool name");
        }
        if kind == RuleKind::Deny && raw.constraints.is_empty() {
            bail!(
                "YAML deny rule for '{}' must define at least one constraint (use deny.tools to block the whole tool)",
                raw.tool
            );
        }
        let reason = raw
            .reason
            .map(|reason| reason.trim().to_owned())
            .filter(|reason| !reason.is_empty());
        let constraints = raw
            .constraints
            .into_iter()
            .map(|(argument, constraint)| {
                Constraint::compile(constraint)
                    .with_context(|| format!("invalid constraint for '{}.{}'", raw.tool, argument))
                    .map(|constraint| (argument, constraint))
            })
            .collect::<Result<_>>()?;
        Ok(Self {
            tool: match kind {
                RuleKind::Allow => raw.tool,
                RuleKind::Deny => canonical_tool_name(&raw.tool).to_owned(),
            },
            reason,
            constraints,
        })
    }

    fn matches(&self, args: &Value) -> Result<(), String> {
        let object = args
            .as_object()
            .ok_or_else(|| "arguments must be a JSON object".to_owned())?;
        for (argument, constraint) in &self.constraints {
            match object.get(argument) {
                Some(value) => constraint.matches(argument, value)?,
                None if constraint.optional => {}
                None => return Err(format!("missing required argument '{argument}'")),
            }
        }
        Ok(())
    }
}

#[cfg(feature = "yaml")]
#[derive(Debug, Clone)]
struct Constraint {
    /// An absent argument passes, so the tool applies its own default.
    optional: bool,
    min: Option<f64>,
    max: Option<f64>,
    max_length: Option<usize>,
    pattern: Option<regex::Regex>,
    allowed: Option<Vec<Value>>,
    items: Option<Box<Constraint>>,
}

#[cfg(feature = "yaml")]
impl Constraint {
    fn compile(raw: RawConstraint) -> Result<Self> {
        if raw.min.is_none()
            && raw.max.is_none()
            && raw.max_length.is_none()
            && raw.pattern.is_none()
            && raw.allowed.is_none()
            && raw.items.is_none()
        {
            bail!("constraint must define at least one check");
        }
        if let (Some(min), Some(max)) = (raw.min, raw.max) {
            if min > max {
                bail!("min cannot be greater than max");
            }
        }
        let pattern = raw
            .pattern
            .map(|pattern| regex::Regex::new(&pattern))
            .transpose()
            .context("invalid regex pattern")?;
        let items = raw
            .items
            .map(|items| {
                if items.optional {
                    bail!("array items cannot be optional");
                }
                Self::compile(*items).map(Box::new)
            })
            .transpose()
            .context("invalid items constraint")?;
        Ok(Self {
            optional: raw.optional,
            min: raw.min,
            max: raw.max,
            max_length: raw.max_length,
            pattern,
            allowed: raw.allowed,
            items,
        })
    }

    fn matches(&self, argument: &str, value: &Value) -> Result<(), String> {
        if self.min.is_some() || self.max.is_some() {
            let number = value
                .as_f64()
                .ok_or_else(|| format!("argument '{argument}' must be a number"))?;
            if let Some(min) = self.min {
                if number < min {
                    return Err(format!("argument '{argument}' must be >= {min}"));
                }
            }
            if let Some(max) = self.max {
                if number > max {
                    return Err(format!("argument '{argument}' must be <= {max}"));
                }
            }
        }
        if self.max_length.is_some() || self.pattern.is_some() {
            let text = value
                .as_str()
                .ok_or_else(|| format!("argument '{argument}' must be a string"))?;
            if let Some(max_length) = self.max_length {
                if text.chars().count() > max_length {
                    return Err(format!(
                        "argument '{argument}' must be at most {max_length} characters"
                    ));
                }
            }
            if let Some(pattern) = &self.pattern {
                if !pattern.is_match(text) {
                    return Err(format!(
                        "argument '{argument}' does not match the required pattern"
                    ));
                }
            }
        }
        if let Some(allowed) = &self.allowed {
            if !allowed.contains(value) {
                return Err(format!(
                    "argument '{argument}' is not in the allowed values"
                ));
            }
        }
        if let Some(items) = &self.items {
            let elements = value
                .as_array()
                .ok_or_else(|| format!("argument '{argument}' must be an array"))?;
            for (index, element) in elements.iter().enumerate() {
                items.matches(&format!("{argument}[{index}]"), element)?;
            }
        }
        Ok(())
    }
}

#[cfg(feature = "rego")]
#[derive(Debug, Clone)]
pub struct RegoPolicy {
    engine: regorus::Engine,
}

#[cfg(feature = "rego")]
impl RegoPolicy {
    fn load_directory(path: &Path) -> Result<Self> {
        let mut files = Vec::new();
        for entry in std::fs::read_dir(path)
            .with_context(|| format!("failed to read Rego policy directory {}", path.display()))?
        {
            let entry = entry.with_context(|| {
                format!(
                    "failed to read an entry in Rego policy directory {}",
                    path.display()
                )
            })?;
            let entry_path = entry.path();
            if entry_path.is_file()
                && entry_path
                    .extension()
                    .and_then(|extension| extension.to_str())
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("rego"))
            {
                files.push(entry_path);
            }
        }
        files.sort();
        if files.is_empty() {
            bail!(
                "Rego policy directory {} contains no .rego files",
                path.display()
            );
        }
        Self::load_files(&files)
    }

    fn load_files(paths: &[PathBuf]) -> Result<Self> {
        let mut engine = regorus::Engine::new();
        for path in paths {
            engine
                .add_policy_from_file(path)
                .with_context(|| format!("failed to load Rego policy {}", path.display()))?;
        }
        engine.set_input_json(r#"{"server":"cua-driver","tool":"","arguments":{}}"#)?;
        match engine
            .eval_rule(REGO_ALLOW_RULE.to_owned())
            .context("failed to validate data.cua.policy.allow")?
        {
            regorus::Value::Bool(_) | regorus::Value::Undefined => {}
            value => bail!("{REGO_ALLOW_RULE} must evaluate to a boolean, got {value:?}"),
        }
        Ok(Self { engine })
    }

    fn evaluate(&self, tool: &str, args: &Value) -> PolicyDecision {
        let input = serde_json::json!({
            "server": "cua-driver",
            "tool": tool,
            "arguments": args,
        });
        let input_json = match serde_json::to_string(&input) {
            Ok(input) => input,
            Err(error) => return PolicyDecision::Error(error.to_string()),
        };
        let mut engine = self.engine.clone();
        if let Err(error) = engine.set_input_json(&input_json) {
            return PolicyDecision::Error(error.to_string());
        }
        match engine.eval_rule(REGO_ALLOW_RULE.to_owned()) {
            Ok(regorus::Value::Bool(true)) => PolicyDecision::Allow,
            Ok(regorus::Value::Bool(false) | regorus::Value::Undefined) => {
                PolicyDecision::Deny(format!("tool '{tool}' is not allowed by the Rego policy"))
            }
            Ok(value) => PolicyDecision::Error(format!(
                "{REGO_ALLOW_RULE} must evaluate to a boolean, got {value:?}"
            )),
            Err(error) => PolicyDecision::Error(error.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(any(feature = "yaml", feature = "rego"))]
    use std::fs;
    use tempfile::tempdir;

    #[cfg(feature = "yaml")]
    fn yaml_policy(source: &str) -> PolicyEngine {
        PolicyEngine::Yaml(YamlPolicy::from_str(source).unwrap())
    }

    #[cfg(feature = "yaml")]
    #[test]
    fn yaml_parses_and_evaluates_tool_lists() {
        let policy = yaml_policy(
            r#"
allow:
  tools: [get_window_state, wait]
deny:
  tools: [shell_execute]
"#,
        );
        assert_eq!(
            policy.evaluate("get_window_state", &serde_json::json!({})),
            PolicyDecision::Allow
        );
        assert!(matches!(
            policy.evaluate("shell_execute", &serde_json::json!({})),
            PolicyDecision::Deny(reason) if reason.contains("explicitly denied")
        ));
    }

    #[cfg(feature = "yaml")]
    #[test]
    fn yaml_is_deny_by_default() {
        let policy = yaml_policy("allow:\n  tools: [get_window_state]\n");
        assert!(matches!(
            policy.evaluate("click", &serde_json::json!({"x": 10, "y": 10})),
            PolicyDecision::Deny(_)
        ));
    }

    #[cfg(feature = "yaml")]
    #[test]
    fn managed_and_user_layers_are_intersected() {
        let managed = yaml_policy("allow:\n  tools: [click, wait]\n");
        let user = yaml_policy("allow:\n  tools: [wait]\n");

        authorize_policy_layers(
            "wait",
            &serde_json::json!({}),
            [("managed", &managed), ("user", &user)],
        )
        .unwrap();

        let denied = authorize_policy_layers(
            "click",
            &serde_json::json!({"x": 1, "y": 2}),
            [("managed", &managed), ("user", &user)],
        )
        .expect_err("user layer must be able to narrow managed allow");
        assert!(denied.to_string().contains("user policy"));
    }

    #[cfg(feature = "yaml")]
    #[test]
    fn policy_hash_is_content_bound_and_stable() {
        let dir = tempdir().unwrap();
        let first = dir.path().join("first.yaml");
        let second = dir.path().join("second.yaml");
        fs::write(&first, "allow:\n  tools: [wait]\n").unwrap();
        fs::write(&second, "allow:\n  tools: [wait]\n").unwrap();
        assert_eq!(
            policy_sha256(&first).unwrap(),
            policy_sha256(&first).unwrap()
        );
        assert_ne!(
            policy_sha256(&first).unwrap(),
            policy_sha256(&second).unwrap(),
            "file identity is included so separately managed sources have distinct provenance"
        );
        fs::write(&first, "allow:\n  tools: [click]\n").unwrap();
        assert_ne!(
            policy_sha256(&first).unwrap(),
            policy_sha256(&second).unwrap()
        );
    }

    #[cfg(feature = "yaml")]
    #[test]
    fn yaml_enforces_numeric_string_and_allowed_constraints() {
        let policy = yaml_policy(
            r#"
allow:
  rules:
    - tool: click
      constraints:
        x: { min: 0, max: 1920 }
        y: { min: 0, max: 1080 }
    - tool: type
      constraints:
        text: { max_length: 5, pattern: "^[a-z]+$" }
    - tool: launch_app
      constraints:
        app:
          allowed: [Calculator, TextEdit]
"#,
        );
        assert_eq!(
            policy.evaluate("click", &serde_json::json!({"x": 1920, "y": 0})),
            PolicyDecision::Allow
        );
        assert!(matches!(
            policy.evaluate("click", &serde_json::json!({"x": 1921, "y": 0})),
            PolicyDecision::Deny(_)
        ));
        assert_eq!(
            policy.evaluate("type", &serde_json::json!({"text": "hello"})),
            PolicyDecision::Allow
        );
        assert!(matches!(
            policy.evaluate("type", &serde_json::json!({"text": "hello!"})),
            PolicyDecision::Deny(_)
        ));
        assert_eq!(
            policy.evaluate("launch_app", &serde_json::json!({"app": "Calculator"})),
            PolicyDecision::Allow
        );
        assert!(matches!(
            policy.evaluate("launch_app", &serde_json::json!({"app": "Terminal"})),
            PolicyDecision::Deny(_)
        ));
    }

    #[cfg(feature = "yaml")]
    #[test]
    fn yaml_optional_constraint_lets_an_absent_argument_take_its_default() {
        let policy = yaml_policy(
            r#"
allow:
  rules:
    - tool: click
      constraints:
        delivery_mode: { optional: true, allowed: [background] }
"#,
        );
        // run_script's app.click sends no delivery_mode.
        assert_eq!(
            policy.evaluate(
                "click",
                &serde_json::json!({"pid": 1, "element_token": "s:1"})
            ),
            PolicyDecision::Allow
        );
        assert_eq!(
            policy.evaluate("click", &serde_json::json!({"delivery_mode": "background"})),
            PolicyDecision::Allow
        );
        assert!(matches!(
            policy.evaluate("click", &serde_json::json!({"delivery_mode": "foreground"})),
            PolicyDecision::Deny(reason) if reason.contains("'delivery_mode' is not in the allowed values")
        ));
    }

    #[cfg(feature = "yaml")]
    #[test]
    fn yaml_constrains_launch_app_path_and_argument_items() {
        let policy = yaml_policy(
            r#"
allow:
  rules:
    - tool: launch_app
      constraints:
        path: { pattern: '^C:\\Windows\\System32\\notepad\.exe$' }
        launch_path: { optional: true, allowed: [] }
        additional_arguments:
          optional: true
          items: { pattern: '^[A-Za-z0-9_.-]+\.txt$' }
"#,
        );
        let notepad = r"C:\Windows\System32\notepad.exe";
        assert_eq!(
            policy.evaluate("launch_app", &serde_json::json!({"path": notepad})),
            PolicyDecision::Allow
        );
        assert_eq!(
            policy.evaluate(
                "launch_app",
                &serde_json::json!({"path": notepad, "additional_arguments": ["notes.txt"]})
            ),
            PolicyDecision::Allow
        );
        assert!(matches!(
            policy.evaluate(
                "launch_app",
                &serde_json::json!({"path": notepad, "additional_arguments": ["notes.txt", "/p"]})
            ),
            PolicyDecision::Deny(reason) if reason.contains("'additional_arguments[1]' does not match")
        ));
        assert!(matches!(
            policy.evaluate(
                "launch_app",
                &serde_json::json!({"path": notepad, "additional_arguments": "notes.txt"})
            ),
            PolicyDecision::Deny(reason) if reason.contains("'additional_arguments' must be an array")
        ));
        // launch_path takes precedence over path, so a matching path must not carry one.
        assert!(matches!(
            policy.evaluate(
                "launch_app",
                &serde_json::json!({"path": notepad, "launch_path": r"C:\Windows\System32\cmd.exe"})
            ),
            PolicyDecision::Deny(reason) if reason.contains("'launch_path' is not in the allowed values")
        ));
        assert!(matches!(
            policy.evaluate("launch_app", &serde_json::json!({"name": "cmd"})),
            PolicyDecision::Deny(reason) if reason.contains("missing required argument 'path'")
        ));
    }

    #[cfg(feature = "yaml")]
    #[test]
    fn yaml_optional_alone_or_on_items_fails_at_load_time() {
        let error = YamlPolicy::from_str(
            "allow:\n  rules:\n    - tool: click\n      constraints:\n        delivery_mode: { optional: true }\n",
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("at least one check"));
        let error = YamlPolicy::from_str(
            "allow:\n  rules:\n    - tool: launch_app\n      constraints:\n        additional_arguments: { items: { optional: true, max_length: 5 } }\n",
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("array items cannot be optional"));
    }

    #[cfg(feature = "yaml")]
    #[test]
    fn explicit_deny_overrides_allow() {
        let policy = yaml_policy(
            "allow:\n  tools: [get_window_state]\ndeny:\n  tools: [get_window_state]\n",
        );
        assert!(matches!(
            policy.evaluate("get_window_state", &serde_json::json!({})),
            PolicyDecision::Deny(_)
        ));
    }

    #[cfg(feature = "yaml")]
    #[test]
    fn empty_tool_names_fail_at_load_time() {
        let error = YamlPolicy::from_str("allow:\n  tools: ['']\n").unwrap_err();
        assert!(error.to_string().contains("empty tool name"));
    }

    #[cfg(feature = "yaml")]
    #[test]
    fn invalid_patterns_fail_at_load_time() {
        let error = YamlPolicy::from_str(
            "allow:\n  rules:\n    - tool: type\n      constraints:\n        text: { pattern: '[' }\n",
        )
        .unwrap_err();
        assert!(error.to_string().contains("invalid constraint"));
    }

    #[cfg(feature = "rego")]
    #[test]
    fn rego_evaluates_allow_and_constraints() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("policy.rego");
        fs::write(
            &path,
            r#"
package cua.policy

default allow = false

allow if {
    input.server == "cua-driver"
    input.tool == "get_window_state"
}

allow if {
    input.tool == "click"
    input.arguments.x >= 0
    input.arguments.x <= 1920
    input.arguments.y >= 0
    input.arguments.y <= 1080
}
"#,
        )
        .unwrap();
        let policy = PolicyEngine::load(&path).unwrap().unwrap();
        assert_eq!(
            policy.evaluate("get_window_state", &serde_json::json!({})),
            PolicyDecision::Allow
        );
        assert_eq!(
            policy.evaluate("click", &serde_json::json!({"x": 20, "y": 30})),
            PolicyDecision::Allow
        );
        assert!(matches!(
            policy.evaluate("click", &serde_json::json!({"x": 2000, "y": 30})),
            PolicyDecision::Deny(_)
        ));
        assert!(matches!(
            policy.evaluate("shell_execute", &serde_json::json!({})),
            PolicyDecision::Deny(_)
        ));
    }

    #[cfg(feature = "rego")]
    #[test]
    fn rego_directory_loads_all_policy_files() {
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("base.rego"),
            "package cua.policy\ndefault allow = false\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("window-state.rego"),
            "package cua.policy\nallow if input.tool == \"get_window_state\"\n",
        )
        .unwrap();
        let policy = PolicyEngine::load(dir.path()).unwrap().unwrap();
        assert_eq!(
            policy.evaluate("get_window_state", &serde_json::json!({})),
            PolicyDecision::Allow
        );
    }

    #[cfg(feature = "yaml")]
    #[test]
    fn policy_uses_canonical_tool_names() {
        let policy = yaml_policy(
            r#"
allow: [type_text]
deny:
  rules:
    - tool: type_text_chars
      reason: restricted text
      constraints:
        text: { allowed: [restricted] }
"#,
        );
        for name in ["type_text", "type_text_chars"] {
            assert_eq!(
                policy.evaluate(name, &serde_json::json!({"text": "restricted"})),
                PolicyDecision::Deny("restricted text".to_owned())
            );
        }
        assert_eq!(
            policy.evaluate("type_text_chars", &serde_json::json!({"text": "hello"})),
            PolicyDecision::Allow
        );
    }

    #[cfg(feature = "rego")]
    #[test]
    fn rego_does_not_receive_internal_transport_arguments() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("policy.rego");
        fs::write(
            &path,
            r#"
package cua.policy

default allow = false

allow if {
    input.tool == "click"
    object.keys(input.arguments) == {"x"}
}
"#,
        )
        .unwrap();
        let policy = PolicyEngine::load(&path).unwrap().unwrap();
        assert_eq!(
            policy.evaluate(
                "click",
                &serde_json::json!({
                    "x": 10,
                    "_session_id": "public-session",
                    "_transport_session_id": "transport-session",
                    "_cua_browser_prepare_mcp_host_approved": true,
                })
            ),
            PolicyDecision::Allow
        );
    }

    #[test]
    fn explicitly_configured_missing_policy_fails_closed() {
        let dir = tempdir().unwrap();
        let missing = dir.path().join("missing.yaml");
        let error = PolicyEngine::load(&missing).unwrap_err();
        assert!(error
            .to_string()
            .contains("configured permission policy path does not exist"));
    }

    #[test]
    fn a_policy_layer_that_failed_to_load_lists_no_tools() {
        assert!(tool_listable_in("list_apps", [Ok(None), Ok(None)]));
        assert!(!tool_listable_in(
            "list_apps",
            [Err("managed policy missing".into()), Ok(None)]
        ));
        assert!(!tool_listable_in(
            "list_apps",
            [Ok(None), Err("user policy missing".into())]
        ));
    }

    #[cfg(feature = "yaml")]
    #[test]
    fn a_loaded_layer_still_filters_listing_when_the_other_is_unset() {
        let policy = yaml_policy("allow:\n  tools: [list_apps]\n");
        assert!(tool_listable_in("list_apps", [Ok(None), Ok(Some(&policy))]));
        assert!(!tool_listable_in("kill_app", [Ok(Some(&policy)), Ok(None)]));
    }

    #[cfg(feature = "yaml")]
    #[test]
    fn yaml_deny_rules_override_allow_tools_and_allow_rules() {
        let policy = yaml_policy(
            r#"
allow:
  tools: [browser_navigate, hotkey]
  rules:
    - tool: launch_app
      constraints:
        app: { pattern: "^[A-Za-z0-9 ]+$" }
deny:
  rules:
    - tool: browser_navigate
      reason: "local file URLs are blocked"
      constraints:
        url: { pattern: "^file://" }
    - tool: hotkey
      constraints:
        keys:
          allowed:
            - [cmd, q]
            - [alt, f4]
    - tool: launch_app
      reason: "Terminal cannot be launched"
      constraints:
        app: { allowed: [Terminal] }
"#,
        );

        assert_eq!(
            policy.evaluate(
                "browser_navigate",
                &serde_json::json!({"url": "https://example.com"})
            ),
            PolicyDecision::Allow
        );
        assert_eq!(
            policy.evaluate(
                "browser_navigate",
                &serde_json::json!({"url": "file:///etc/passwd"})
            ),
            PolicyDecision::Deny("local file URLs are blocked".to_owned())
        );

        assert_eq!(
            policy.evaluate("hotkey", &serde_json::json!({"keys": ["cmd", "c"]})),
            PolicyDecision::Allow
        );
        assert_eq!(
            policy.evaluate("hotkey", &serde_json::json!({"keys": ["cmd", "q"]})),
            PolicyDecision::Deny("tool 'hotkey' matched a YAML deny rule".to_owned())
        );

        assert_eq!(
            policy.evaluate("launch_app", &serde_json::json!({"app": "Calculator"})),
            PolicyDecision::Allow
        );
        assert_eq!(
            policy.evaluate("launch_app", &serde_json::json!({"app": "Terminal"})),
            PolicyDecision::Deny("Terminal cannot be launched".to_owned())
        );
    }

    #[cfg(feature = "yaml")]
    #[test]
    fn yaml_deny_entries_shorthand_and_deny_tools_precedence() {
        let policy = yaml_policy(
            r#"
allow:
  tools: [browser_navigate, shell_execute]
deny:
  - shell_execute
  - tool: browser_navigate
    reason: "metadata endpoint is blocked"
    constraints:
      url: { pattern: "^http://169\\.254\\.169\\.254/" }
"#,
        );

        assert_eq!(
            policy.evaluate("shell_execute", &serde_json::json!({})),
            PolicyDecision::Deny("tool 'shell_execute' is explicitly denied".to_owned())
        );
        assert_eq!(
            policy.evaluate(
                "browser_navigate",
                &serde_json::json!({"url": "http://169.254.169.254/latest/meta-data/"})
            ),
            PolicyDecision::Deny("metadata endpoint is blocked".to_owned())
        );
        assert_eq!(
            policy.evaluate(
                "browser_navigate",
                &serde_json::json!({"url": "https://docs.cua.ai"})
            ),
            PolicyDecision::Allow
        );
    }

    #[cfg(feature = "yaml")]
    #[test]
    fn yaml_deny_rule_cannot_weaken_deny_tools_and_keeps_tool_listable_when_allowed() {
        let policy = yaml_policy(
            r#"
allow:
  tools: [browser_navigate, kill_app]
deny:
  tools: [kill_app]
  rules:
    - tool: browser_navigate
      reason: "local file URLs are blocked"
      constraints:
        url: { pattern: "^file://" }
    - tool: kill_app
      reason: "conditional deny must not weaken deny.tools"
      constraints:
        name: { allowed: [Finder] }
"#,
        );

        assert!(policy.is_potentially_listable("browser_navigate"));
        assert!(!policy.is_potentially_listable("kill_app"));
        assert_eq!(
            policy.evaluate("kill_app", &serde_json::json!({"name": "Notes"})),
            PolicyDecision::Deny("tool 'kill_app' is explicitly denied".to_owned())
        );
    }

    #[cfg(feature = "yaml")]
    #[test]
    fn yaml_deny_rule_rejects_empty_constraints_and_unknown_fields() {
        let empty_constraints = YamlPolicy::from_str(
            r#"
allow:
  tools: [browser_navigate]
deny:
  rules:
    - tool: browser_navigate
"#,
        )
        .unwrap_err();
        assert!(
            format!("{empty_constraints:#}").contains("must define at least one constraint"),
            "{empty_constraints:#}"
        );

        let unknown_field = YamlPolicy::from_str(
            r#"
allow:
  tools: [browser_navigate]
deny:
  rulez: []
"#,
        )
        .unwrap_err();
        assert!(!unknown_field.to_string().is_empty());
    }

    #[cfg(feature = "yaml")]
    #[test]
    fn yaml_deny_rules_ignore_reserved_transport_arguments() {
        let policy = yaml_policy(
            r#"
allow:
  tools: [type_text]
deny:
  rules:
    - tool: type_text
      reason: "reserved session id should not be visible to policy rules"
      constraints:
        _session_id: { pattern: ".+" }
"#,
        );
        assert_eq!(
            policy.evaluate(
                "type_text_chars",
                &serde_json::json!({
                    "text": "hello",
                    "_session_id": "public-session",
                })
            ),
            PolicyDecision::Allow
        );
    }

    #[cfg(feature = "yaml")]
    #[test]
    fn validate_and_evaluate_policy_paths_intersect_managed_and_user_layers() {
        let dir = tempdir().unwrap();
        let managed = dir.path().join("managed.yaml");
        let user = dir.path().join("user.yaml");
        fs::write(
            &managed,
            r#"
allow:
  tools: [browser_navigate, click]
deny:
  rules:
    - tool: browser_navigate
      reason: "managed ceiling blocks file URLs"
      constraints:
        url: { pattern: "^file://" }
"#,
        )
        .unwrap();
        fs::write(
            &user,
            r#"
allow:
  tools: [browser_navigate, click]
deny:
  rules:
    - tool: browser_navigate
      reason: "user blocks localhost"
      constraints:
        url: { pattern: "^https?://localhost" }
"#,
        )
        .unwrap();

        let summary = validate_policy_path(&managed).unwrap();
        assert_eq!(summary.format, "yaml");
        assert_eq!(summary.allow_tools, Some(2));
        assert_eq!(summary.allow_rules, Some(0));
        assert_eq!(summary.deny_tools, Some(0));
        assert_eq!(summary.deny_rules, Some(1));
        assert_eq!(summary.sha256.len(), 64);

        let allowed = evaluate_policy_paths(
            Some(&managed),
            Some(&user),
            "browser_navigate",
            &serde_json::json!({"url": "https://example.com"}),
        )
        .unwrap();
        assert!(allowed.allowed);
        assert_eq!(allowed.decision, PolicyDecision::Allow);
        assert_eq!(allowed.layer_results.len(), 2);
        assert!(allowed.layer_results.iter().all(|layer| layer.allowed));

        let managed_denied = evaluate_policy_paths(
            Some(&managed),
            Some(&user),
            "browser_navigate",
            &serde_json::json!({"url": "file:///etc/hosts"}),
        )
        .unwrap();
        assert!(!managed_denied.allowed);
        assert_eq!(
            managed_denied.decision,
            PolicyDecision::Deny("managed policy: managed ceiling blocks file URLs".to_owned())
        );
        assert!(!managed_denied.layer_results[0].allowed);
        assert!(managed_denied.layer_results[1].allowed);

        let user_denied = evaluate_policy_paths(
            Some(&managed),
            Some(&user),
            "browser_navigate",
            &serde_json::json!({"url": "http://localhost:8080"}),
        )
        .unwrap();
        assert!(!user_denied.allowed);
        assert_eq!(
            user_denied.decision,
            PolicyDecision::Deny("user policy: user blocks localhost".to_owned())
        );
        assert!(user_denied.layer_results[0].allowed);
        assert!(!user_denied.layer_results[1].allowed);
    }

    #[cfg(feature = "rego")]
    #[test]
    fn validate_policy_path_supports_rego() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("policy.rego");
        fs::write(
            &path,
            "package cua.policy\ndefault allow = false\nallow if input.tool == \"wait\"\n",
        )
        .unwrap();
        let summary = validate_policy_path(&path).unwrap();
        assert_eq!(summary.format, "rego");
        assert_eq!(summary.allow_tools, None);
        assert_eq!(summary.deny_rules, None);

        let report =
            evaluate_policy_paths(None, Some(&path), "wait", &serde_json::json!({})).unwrap();
        assert!(report.allowed);
        assert_eq!(report.decision, PolicyDecision::Allow);
    }
}
