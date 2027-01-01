// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Released JSON and YAML inputs had deny-overrides semantics. Compile them
//! once, in decreasing severity, with any fallback as the final wildcard.
use super::*;
use std::collections::BTreeSet;

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Document {
    delivery: Option<LegacyDelivery>,
    disabled_tools: BTreeSet<String>,
    default_decision: Option<Decision>,
    rules: Vec<Entry>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum LegacyDelivery {
    BackgroundOnly,
    ForegroundOnly,
    Both,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    tool: String,
    decision: Decision,
    #[serde(default)]
    constraints: BTreeMap<String, Constraint>,
}

impl Entry {
    fn compile(self) -> Result<Rule, String> {
        if self.tool.trim().is_empty() || !self.constraints.values().all(Constraint::valid) {
            return Err("invalid policy rule or constraint".into());
        }
        let mut rule = Rule::new(self.tool, self.decision);
        rule.when.constraints = self.constraints;
        Ok(rule)
    }
}

impl Document {
    fn compile(self) -> Result<Policy, String> {
        let mut rules = Vec::new();
        let deny = match self.delivery {
            Some(LegacyDelivery::BackgroundOnly) => Some(Delivery::Foreground),
            Some(LegacyDelivery::ForegroundOnly) => Some(Delivery::Background),
            _ => None,
        };
        if deny.is_some() {
            let mut rule = Rule::new("*", Decision::Deny);
            rule.when.delivery = deny.map(DeliveryMatch::Requested);
            rules.push(rule);
        }
        rules.extend(
            self.disabled_tools
                .into_iter()
                .map(|t| Rule::new(t, Decision::Deny)),
        );
        for entry in self.rules {
            rules.push(entry.compile()?);
        }
        rules.sort_by_key(|r| std::cmp::Reverse(r.decision));
        if let Some(otherwise) = self.default_decision {
            rules.push(Rule::new("*", otherwise));
        }
        Ok(Policy {
            rules,
            ..Policy::default()
        })
    }
}

impl Restrictions {
    pub fn parse(source: &str) -> Result<Self, String> {
        // A YAML mapping rejects duplicate keys before converting to JSON.
        let raw: serde_yaml_ng::Value =
            serde_yaml_ng::from_str(source).map_err(|e| e.to_string())?;
        let mut doc = serde_json::to_value(raw).map_err(|e| e.to_string())?;
        let fields = doc
            .as_object_mut()
            .filter(|o| !o.is_empty())
            .ok_or("expected a nonempty restrictions document")?;
        let excluded = fields.remove("excluded_apps");
        let compiled = if fields
            .keys()
            .any(|k| matches!(k.as_str(), "allow" | "deny" | "ask"))
        {
            if !fields
                .keys()
                .all(|k| matches!(k.as_str(), "allow" | "deny" | "ask"))
            {
                return Err("unknown policy field".into());
            }
            Policy::lists(&doc)?
        } else {
            if fields.values().any(Value::is_null) {
                return Err("invalid policy field".into());
            }
            let empty = fields.len() == 1
                && fields
                    .get("rules")
                    .and_then(Value::as_array)
                    .is_some_and(Vec::is_empty);
            let mut input: Document = serde_json::from_value(doc).map_err(|e| e.to_string())?;
            if !empty {
                input.default_decision.get_or_insert(Decision::Allow);
            }
            input.compile()?
        };
        let mut policy = Self::from(compiled);
        if let Some(value) = excluded {
            policy = policy.with_excluded_apps(
                serde_json::from_value(value).map_err(|e| format!("invalid excluded_apps: {e}"))?,
            )?;
        }
        Ok(policy)
    }
}

impl Policy {
    pub(super) fn lists(doc: &Value) -> Result<Self, String> {
        let mut result = Document::default();
        for (key, decision) in [
            ("allow", Decision::Allow),
            ("ask", Decision::Ask),
            ("deny", Decision::Deny),
        ] {
            let Some(section) = doc.get(key) else {
                continue;
            };
            let entries = if let Some(list) = section.as_array() {
                list.clone()
            } else {
                let mut list = vec![];
                for (field, values) in section.as_object().ok_or("invalid policy section")? {
                    if !matches!(field.as_str(), "tools" | "rules") {
                        return Err("unknown policy list".into());
                    }
                    list.extend_from_slice(values.as_array().ok_or("expected tool list")?);
                }
                list
            };
            for entry in entries {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Item {
                    tool: String,
                    #[serde(default)]
                    constraints: BTreeMap<String, Constraint>,
                }
                let Item { tool, constraints } = match entry {
                    Value::String(tool) => Item {
                        tool,
                        constraints: BTreeMap::new(),
                    },
                    value => serde_json::from_value(value).map_err(|e| e.to_string())?,
                };
                if tool.trim().is_empty() {
                    return Err("empty tool name".into());
                }
                if decision == Decision::Deny && tool != "*" && constraints.is_empty() {
                    result.disabled_tools.insert(tool);
                } else {
                    result.rules.push(Entry {
                        tool,
                        decision,
                        constraints,
                    });
                }
            }
        }
        result.compile()
    }
}
