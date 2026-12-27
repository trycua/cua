// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Optional permission-policy enforcement for MCP tool calls.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::authority::compiled_policy;

pub const POLICY_FILE_ENV: &str = "CUA_DRIVER_POLICY_FILE";
pub const MANAGED_POLICY_FILE_ENV: &str = "CUA_DRIVER_MANAGED_POLICY_FILE";
#[cfg(feature = "rego")]
const REGO_ALLOW_RULE: &str = "data.cua.policy.allow";

/// What a document's tool lists say about one tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolDecision {
    Allow,
    Deny,
    Undeclared,
}

/// The tools a YAML policy or a capability manifest names outright. A denial
/// wins over an allow.
#[derive(Debug, Clone)]
pub(crate) struct ToolLists {
    pub(crate) allow: HashSet<String>,
    pub(crate) deny: HashSet<String>,
}

impl ToolLists {
    pub(crate) fn decision(&self, tool: &str) -> ToolDecision {
        if self.deny.contains(tool) {
            ToolDecision::Deny
        } else if self.allow.contains(tool) {
            ToolDecision::Allow
        } else {
            ToolDecision::Undeclared
        }
    }
}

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
    pub fn load(path: &Path) -> Result<Self> {
        require_policy_path(path)?;
        let extension = if path.is_dir() {
            // A directory holds one policy, split over its .rego files.
            "rego".to_owned()
        } else {
            path.extension()
                .and_then(|extension| extension.to_str())
                .map(str::to_ascii_lowercase)
                .ok_or_else(|| {
                    anyhow::anyhow!("policy file has no supported extension: {}", path.display())
                })?
        };
        match extension.as_str() {
            #[cfg(feature = "yaml")]
            "yaml" | "yml" => Ok(Self::Yaml(YamlPolicy::load(path)?)),
            #[cfg(not(feature = "yaml"))]
            "yaml" | "yml" => bail!("YAML policy support is not enabled"),
            #[cfg(feature = "rego")]
            "rego" => Ok(Self::Rego(Box::new(RegoPolicy::load(path)?))),
            #[cfg(not(feature = "rego"))]
            "rego" => bail!("Rego policy support is not enabled"),
            _ => bail!(
                "unsupported policy format for {}; expected .yaml, .yml, .rego, or a directory",
                path.display()
            ),
        }
    }

    pub fn evaluate(&self, tool: &str, args: &Value) -> PolicyDecision {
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
            Self::Yaml(policy) => {
                let (allow_tools, allow_rules, deny_tools, deny_rules) = policy.counts();
                PolicySummary {
                    path: path.display().to_string(),
                    format: "yaml".to_owned(),
                    sha256,
                    allow_tools: Some(allow_tools),
                    allow_rules: Some(allow_rules),
                    deny_tools: Some(deny_tools),
                    deny_rules: Some(deny_rules),
                }
            }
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

fn require_policy_path(path: &Path) -> Result<()> {
    if !path.exists() {
        bail!(
            "configured permission policy path does not exist: {}",
            path.display()
        );
    }
    Ok(())
}

/// The files behind a configured path: the file itself, or a directory's
/// `.rego` files in name order.
fn policy_files(path: &Path) -> Result<Vec<PathBuf>> {
    require_policy_path(path)?;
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

/// One immutable policy layer and the hash of the files it was read from.
#[derive(Debug)]
pub(crate) struct PolicyLayer {
    engine: PolicyEngine,
    sha256: String,
}

/// A layer the launcher configured, `None` when it configured none, or why
/// it did not load.
pub(crate) type ConfiguredLayer = Result<Option<PolicyLayer>, String>;

fn load_policy_layer_from_path(path: &Path) -> Result<PolicyLayer> {
    let sha256 = policy_sha256(path)?;
    let engine = PolicyEngine::load(path)?;
    if policy_sha256(path)? != sha256 {
        bail!(
            "configured permission policy changed while it was being loaded: {}",
            path.display()
        );
    }
    Ok(PolicyLayer { engine, sha256 })
}

pub(crate) fn load_configured_layer(env_name: &str) -> ConfiguredLayer {
    std::env::var_os(env_name)
        .map(|path| load_policy_layer_from_path(Path::new(&path)))
        .transpose()
        .map_err(|error| error.to_string())
}

/// Validate a YAML or Rego policy path without touching process-global state.
pub fn validate_policy_path(path: &Path) -> Result<PolicySummary> {
    let layer = load_policy_layer_from_path(path)?;
    Ok(layer.engine.summary(path, layer.sha256))
}

/// Load and evaluate one or two policy layers offline without touching
/// process-global state. Managed and user layers are combined in the same
/// order as [`authorize_tool_call`].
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
        tool: tool.to_owned(),
        decision: effective_decision,
        allowed,
        layer_results,
    })
}

fn layer_field<'a, T>(
    layer: &'a ConfiguredLayer,
    field: impl FnOnce(&'a PolicyLayer) -> T,
) -> Result<Option<T>, String> {
    match layer {
        Ok(layer) => Ok(layer.as_ref().map(field)),
        Err(error) => Err(error.clone()),
    }
}

/// Return the process-wide policy configured through [`POLICY_FILE_ENV`].
/// The file is loaded once so stdio and HTTP requests use the same immutable
/// policy snapshot for the lifetime of the driver process.
pub fn configured_policy() -> Result<Option<&'static PolicyEngine>, String> {
    layer_field(&compiled_policy().user, |layer| &layer.engine)
}

/// Return the immutable administrator-owned ceiling. A user policy is always
/// intersected with this layer and can never widen it.
pub fn configured_managed_policy() -> Result<Option<&'static PolicyEngine>, String> {
    layer_field(&compiled_policy().managed, |layer| &layer.engine)
}

pub fn user_policy_sha256() -> Result<Option<String>, String> {
    layer_field(&compiled_policy().user, |layer| layer.sha256.clone())
}

pub fn managed_policy_sha256() -> Result<Option<String>, String> {
    layer_field(&compiled_policy().managed, |layer| layer.sha256.clone())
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
    let [managed, user] = configured_layers()?;
    let layers = [("managed", managed), ("user", user)]
        .into_iter()
        .filter_map(|(name, policy)| Some((name, policy?)));
    authorize_policy_layers(tool, args, layers)
}

/// The managed and the user policy, once both have loaded.
fn configured_layers() -> Result<[Option<&'static PolicyEngine>; 2], AuthorizationError> {
    let failed = |layer: &str, message| AuthorizationError::Loading(format!("{layer}: {message}"));
    Ok([
        configured_managed_policy().map_err(|error| failed("managed policy", error))?,
        configured_policy().map_err(|error| failed("user policy", error))?,
    ])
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
    configured_layers().map(drop)
}

#[cfg(feature = "yaml")]
pub use yaml::YamlPolicy;

/// The YAML policy format: tool lists, plus argument-scoped allow and deny
/// rules.
#[cfg(feature = "yaml")]
mod yaml {
    use std::collections::BTreeMap;

    use serde::Deserialize;

    use super::*;

    #[derive(Debug, Clone)]
    pub struct YamlPolicy {
        tools: ToolLists,
        rules: Vec<Rule>,
        deny_rules: Vec<Rule>,
    }

    impl YamlPolicy {
        pub(super) fn load(path: &Path) -> Result<Self> {
            let source = std::fs::read_to_string(path)
                .with_context(|| format!("failed to read YAML policy {}", path.display()))?;
            Self::from_str(&source)
                .with_context(|| format!("failed to parse YAML policy {}", path.display()))
        }

        pub(super) fn from_str(source: &str) -> Result<Self> {
            let document: RawPolicy = serde_yaml_ng::from_str(source)?;
            let (allow, raw_allow_rules) = document.allow.into_parts();
            let (deny, raw_deny_rules) = document.deny.into_parts();
            if allow.iter().chain(&deny).any(|tool| tool.trim().is_empty()) {
                bail!("YAML tool lists cannot contain an empty tool name");
            }
            let rules = raw_allow_rules
                .into_iter()
                .map(|rule| Rule::compile(rule, RuleKind::Allow))
                .collect::<Result<_>>()?;
            let deny_rules = raw_deny_rules
                .into_iter()
                .map(|rule| Rule::compile(rule, RuleKind::Deny))
                .collect::<Result<_>>()?;
            Ok(Self {
                tools: ToolLists {
                    allow: allow.into_iter().collect(),
                    deny: deny.into_iter().collect(),
                },
                rules,
                deny_rules,
            })
        }

        pub(super) fn counts(&self) -> (usize, usize, usize, usize) {
            (
                self.tools.allow.len(),
                self.rules.len(),
                self.tools.deny.len(),
                self.deny_rules.len(),
            )
        }

        fn rules_for<'a>(&'a self, tool: &'a str) -> impl Iterator<Item = &'a Rule> {
            self.rules.iter().filter(move |rule| rule.tool == tool)
        }

        fn deny_rules_for<'a>(&'a self, tool: &'a str) -> impl Iterator<Item = &'a Rule> {
            self.deny_rules.iter().filter(move |rule| rule.tool == tool)
        }

        pub(super) fn evaluate(&self, tool: &str, args: &Value) -> PolicyDecision {
            let tool_decision = self.tools.decision(tool);
            if tool_decision == ToolDecision::Deny {
                return PolicyDecision::Deny(format!("tool '{tool}' is explicitly denied"));
            }
            for rule in self.deny_rules_for(tool) {
                if rule.matches(args).is_ok() {
                    return PolicyDecision::Deny(
                        rule.reason
                            .clone()
                            .unwrap_or_else(|| format!("tool '{tool}' matched a YAML deny rule")),
                    );
                }
            }
            if tool_decision == ToolDecision::Allow {
                return PolicyDecision::Allow;
            }
            let mut failures = Vec::new();
            for rule in self.rules_for(tool) {
                match rule.matches(args) {
                    Ok(()) => return PolicyDecision::Allow,
                    Err(reason) => failures.push(reason),
                }
            }
            PolicyDecision::Deny(if failures.is_empty() {
                format!("tool '{tool}' is not allowed by the YAML policy")
            } else {
                format!(
                    "tool '{tool}' argument constraints were not satisfied: {}",
                    failures.join("; ")
                )
            })
        }

        /// Returns `true` when the tool is not explicitly denied and has at
        /// least one potential allow path (an unconditional entry in
        /// `allow.tools` or an entry in `allow.rules`). This is the correct
        /// predicate for advertising a tool in `tools/list`: the tool may be
        /// conditionally allowed, so we must not hide it just because a call
        /// with empty arguments would be denied by unsatisfied constraints.
        pub(super) fn is_potentially_listable(&self, tool: &str) -> bool {
            match self.tools.decision(tool) {
                ToolDecision::Allow => true,
                ToolDecision::Deny => false,
                ToolDecision::Undeclared => self.rules_for(tool).next().is_some(),
            }
        }
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct RawPolicy {
        #[serde(default)]
        allow: RawSection,
        #[serde(default)]
        deny: RawSection,
    }

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum RawSection {
        Detailed(RawSectionDetailed),
        Entries(Vec<RawPolicyEntry>),
    }

    #[derive(Default, Deserialize)]
    #[serde(default, deny_unknown_fields)]
    struct RawSectionDetailed {
        tools: Vec<String>,
        rules: Vec<RawRule>,
    }

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum RawPolicyEntry {
        Tool(String),
        Rule(RawRule),
    }

    impl Default for RawSection {
        fn default() -> Self {
            Self::Detailed(RawSectionDetailed::default())
        }
    }

    impl RawSection {
        fn into_parts(self) -> (Vec<String>, Vec<RawRule>) {
            match self {
                Self::Detailed(section) => (section.tools, section.rules),
                Self::Entries(entries) => {
                    let (mut tools, mut rules) = (Vec::new(), Vec::new());
                    for entry in entries {
                        match entry {
                            RawPolicyEntry::Tool(tool) => tools.push(tool),
                            RawPolicyEntry::Rule(rule) => rules.push(rule),
                        }
                    }
                    (tools, rules)
                }
            }
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum RuleKind {
        Allow,
        Deny,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct RawRule {
        tool: String,
        #[serde(default)]
        reason: Option<String>,
        #[serde(default)]
        constraints: BTreeMap<String, RawConstraint>,
    }

    #[derive(Deserialize)]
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

    #[derive(Debug, Clone)]
    struct Rule {
        tool: String,
        reason: Option<String>,
        constraints: BTreeMap<String, Constraint>,
    }

    impl Rule {
        fn compile(raw: RawRule, kind: RuleKind) -> Result<Self> {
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
                        .with_context(|| {
                            format!("invalid constraint for '{}.{}'", raw.tool, argument)
                        })
                        .map(|constraint| (argument, constraint))
                })
                .collect::<Result<_>>()?;
            Ok(Self {
                tool: raw.tool,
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
}

#[cfg(feature = "rego")]
#[derive(Debug, Clone)]
pub struct RegoPolicy {
    engine: regorus::Engine,
}

#[cfg(feature = "rego")]
impl RegoPolicy {
    fn load(path: &Path) -> Result<Self> {
        let files = policy_files(path)?;
        if files.is_empty() {
            bail!(
                "Rego policy directory {} contains no .rego files",
                path.display()
            );
        }
        let mut engine = regorus::Engine::new();
        for path in &files {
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
  tools: [get_window_state, list_windows]
deny:
  tools: [clipboard_read]
"#,
        );
        assert_eq!(
            policy.evaluate("get_window_state", &serde_json::json!({})),
            PolicyDecision::Allow
        );
        assert!(matches!(
            policy.evaluate("clipboard_read", &serde_json::json!({})),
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
        let managed = yaml_policy("allow:\n  tools: [click, get_config]\n");
        let user = yaml_policy("allow:\n  tools: [get_config]\n");

        authorize_policy_layers(
            "get_config",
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
        fs::write(&first, "allow:\n  tools: [get_config]\n").unwrap();
        fs::write(&second, "allow:\n  tools: [get_config]\n").unwrap();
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
        // A call may leave out delivery_mode.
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
        let policy = PolicyEngine::load(&path).unwrap();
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
            policy.evaluate("clipboard_read", &serde_json::json!({})),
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
        let policy = PolicyEngine::load(dir.path()).unwrap();
        assert_eq!(
            policy.evaluate("get_window_state", &serde_json::json!({})),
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
        let policy = PolicyEngine::load(&path).unwrap();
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
                "type_text",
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
