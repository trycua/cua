// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Check policy files without a daemon. Parsing, layering and evaluation are
//! the driver's own, so an offline answer cannot differ from enforcement.
//! Permission modes, capability manifests and session restrictions are not
//! policy files and can narrow a call further at run time. `excluded_apps` is
//! applied to the live target of a call, so an offline check cannot apply it.

use super::*;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::path::Path;

/// How many entries of one decision name a tool alone, and how many also
/// constrain its arguments.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct RuleCounts {
    pub tools: usize,
    pub rules: usize,
}

/// One valid policy file.
#[derive(Debug, Clone, Serialize)]
pub struct PolicyFile {
    /// `managed` or `user`.
    pub layer: &'static str,
    pub sha256: String,
    pub allow: RuleCounts,
    pub ask: RuleCounts,
    pub deny: RuleCounts,
    #[serde(skip)]
    restrictions: Restrictions,
}

impl PolicyFile {
    pub fn load(layer: &'static str, path: &Path) -> Result<Self, String> {
        let (source, restrictions) = Restrictions::read_policy_file(path)?;
        let count = |wanted: Decision| {
            let mut counts = RuleCounts::default();
            for rule in &restrictions.rules {
                match rule {
                    Rule::Tool {
                        decision,
                        constraints,
                        ..
                    } if *decision == wanted => {
                        if constraints.is_empty() {
                            counts.tools += 1;
                        } else {
                            counts.rules += 1;
                        }
                    }
                    _ => {}
                }
            }
            counts
        };
        let mut deny = count(Decision::Deny);
        deny.tools += restrictions.disabled_tools.len();
        Ok(Self {
            layer,
            sha256: format!("{:x}", Sha256::digest(source.as_bytes())),
            allow: count(Decision::Allow),
            ask: count(Decision::Ask),
            deny,
            restrictions,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "outcome", content = "reason", rename_all = "snake_case")]
pub enum PolicyDecision {
    Allow,
    /// The driver asks for approval before it runs the call.
    Ask,
    Deny(String),
}

impl From<Result<Decision, String>> for PolicyDecision {
    fn from(result: Result<Decision, String>) -> Self {
        match result {
            Ok(Decision::Allow) => Self::Allow,
            Ok(Decision::Ask) => Self::Ask,
            Ok(Decision::Deny) => Self::Deny("denied by policy".into()),
            Err(reason) => Self::Deny(reason),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct LayerReport {
    pub layer: &'static str,
    pub decision: PolicyDecision,
}

#[derive(Debug, Clone, Serialize)]
pub struct PolicyReport {
    pub tool: String,
    /// True only for [`PolicyDecision::Allow`].
    pub allowed: bool,
    pub decision: PolicyDecision,
    pub layer_results: Vec<LayerReport>,
}

/// Evaluate one call as a driver started with exactly these files would.
pub fn evaluate_policy_files(files: &[PolicyFile], tool: &str, args: &Value) -> PolicyReport {
    let base = startup::combine_policies(files.iter().map(|file| &file.restrictions));
    // Every layer answers under the combined base, because an extension tool
    // that one layer names is admitted for all of them.
    let decide = |policy: &Restrictions| {
        policy
            .check_under(&base, tool, Arguments::wire(args), &Evidence::default())
            .into()
    };
    let decision: PolicyDecision = decide(&base);
    PolicyReport {
        tool: tool.to_owned(),
        allowed: decision == PolicyDecision::Allow,
        decision,
        layer_results: files
            .iter()
            .map(|file| LayerReport {
                layer: file.layer,
                decision: decide(&file.restrictions),
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn file(layer: &'static str, source: &str) -> PolicyFile {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("policy.yaml");
        std::fs::write(&path, source).unwrap();
        PolicyFile::load(layer, &path).unwrap()
    }

    #[test]
    fn counts_separate_whole_tools_from_argument_rules() {
        let policy = file(
            "user",
            "allow: [type_text, click]\nask: [launch_app]\ndeny:\n  tools: [kill_app]\n  rules:\n    - tool: type_text\n      constraints: { text: { pattern: sudo } }\n",
        );
        let counts = |tools, rules| RuleCounts { tools, rules };
        assert_eq!(policy.allow, counts(2, 0));
        assert_eq!(policy.ask, counts(1, 0));
        assert_eq!(policy.deny, counts(1, 1));
        assert_eq!(policy.sha256.len(), 64);
    }

    /// The report must be the enforcement answer for the same documents.
    #[test]
    fn a_report_agrees_with_the_enforced_restrictions() {
        let managed = file(
            "managed",
            "allow: ['*']\ndeny:\n  rules:\n    - tool: type_text\n      constraints: { text: { pattern: sudo } }\n",
        );
        let user = file("user", "allow: [type_text, echo]\nask: [launch_app]\n");
        let enforced = Restrictions::default()
            .intersect(&managed.restrictions)
            .intersect(&user.restrictions);
        let files = [managed, user];
        for (tool, args, expected) in [
            ("type_text", json!({"text":"hi"}), Decision::Allow),
            ("type_text", json!({"text":"sudo ls"}), Decision::Deny),
            ("launch_app", json!({"name":"Safari"}), Decision::Ask),
            ("click", json!({"x":1,"y":1}), Decision::Deny),
            // Outside the reviewed catalog: named by one layer, then by none.
            ("echo", json!({}), Decision::Allow),
            ("unknown_tool", json!({}), Decision::Deny),
        ] {
            let report = evaluate_policy_files(&files, tool, &args);
            let outcome = match report.decision {
                PolicyDecision::Allow => Decision::Allow,
                PolicyDecision::Ask => Decision::Ask,
                PolicyDecision::Deny(_) => Decision::Deny,
            };
            assert_eq!(outcome, expected, "{tool} {args}");
            assert_eq!(outcome, enforced.decision(tool, &args), "{tool} {args}");
            assert_eq!(report.allowed, expected == Decision::Allow, "{tool}");
        }
        let echo = evaluate_policy_files(&files, "echo", &json!({}));
        assert!(echo
            .layer_results
            .iter()
            .all(|layer| layer.decision == PolicyDecision::Allow));
    }
}
