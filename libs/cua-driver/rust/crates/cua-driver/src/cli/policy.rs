// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `cua-driver policy`: offline permission policy validation and dry-run
//! tool-call evaluation. Never contacts a daemon and never touches the
//! process-global policy authority.

use super::args::{PolicyCheckArgs, PolicyCommand};

pub(super) fn run(command: PolicyCommand) {
    match command {
        PolicyCommand::Check(args) => run_check(args),
    }
}

fn run_check(args: PolicyCheckArgs) {
    let user_path = args.policy_file.as_path();
    let managed_path = args.managed.as_deref();

    match args.tool.as_deref() {
        None => {
            if args.args.is_some() {
                eprintln!("`--args` requires `--tool <name>`.");
                super::exit(64);
            }
            let mut layers = Vec::with_capacity(2);
            if let Some(managed) = managed_path {
                match cua_driver_core::policy::validate_policy_path(managed) {
                    Ok(summary) => layers.push(("managed", summary)),
                    Err(error) => {
                        eprintln!("cua-driver policy check: managed policy: {error:#}");
                        super::exit(1);
                    }
                }
            }
            match cua_driver_core::policy::validate_policy_path(user_path) {
                Ok(summary) => layers.push(("user", summary)),
                Err(error) => {
                    eprintln!("cua-driver policy check: {error:#}");
                    super::exit(1);
                }
            }

            if args.json {
                let layers_json: Vec<serde_json::Value> = layers
                    .iter()
                    .map(|(layer, summary)| {
                        let mut value = serde_json::to_value(summary)
                            .expect("PolicySummary serializes to JSON");
                        if let Some(object) = value.as_object_mut() {
                            object.insert(
                                "layer".to_owned(),
                                serde_json::Value::String((*layer).to_owned()),
                            );
                        }
                        value
                    })
                    .collect();
                let payload = serde_json::json!({
                    "status": "valid",
                    "layers": layers_json,
                });
                println!(
                    "{}",
                    serde_json::to_string_pretty(&payload).expect("serialize policy check output")
                );
            } else if layers.len() == 1 {
                let (_, summary) = &layers[0];
                println!(
                    "VALID {} policy (sha256: {})",
                    summary.format, summary.sha256
                );
                if let (Some(allow_tools), Some(allow_rules), Some(deny_tools), Some(deny_rules)) = (
                    summary.allow_tools,
                    summary.allow_rules,
                    summary.deny_tools,
                    summary.deny_rules,
                ) {
                    println!("  allow: {allow_tools} tools, {allow_rules} rules");
                    println!("  deny:  {deny_tools} tools, {deny_rules} rules");
                }
            } else {
                println!("VALID policy layers");
                for (layer, summary) in &layers {
                    if let (
                        Some(allow_tools),
                        Some(allow_rules),
                        Some(deny_tools),
                        Some(deny_rules),
                    ) = (
                        summary.allow_tools,
                        summary.allow_rules,
                        summary.deny_tools,
                        summary.deny_rules,
                    ) {
                        println!(
                            "  {layer:<7} {} (sha256: {}, allow: {allow_tools} tools / {allow_rules} rules, deny: {deny_tools} tools / {deny_rules} rules)",
                            summary.format, summary.sha256
                        );
                    } else {
                        println!(
                            "  {layer:<7} {} (sha256: {})",
                            summary.format, summary.sha256
                        );
                    }
                }
            }
        }
        Some(tool_name) => {
            let args_value = match args.args.as_deref() {
                Some(raw) => match serde_json::from_str::<serde_json::Value>(raw) {
                    Ok(value) if value.is_object() => value,
                    Ok(_) => {
                        eprintln!("cua-driver policy check: `--args` must be a JSON object");
                        super::exit(64);
                    }
                    Err(error) => {
                        eprintln!("cua-driver policy check: invalid JSON in `--args`: {error}");
                        super::exit(64);
                    }
                },
                None => serde_json::json!({}),
            };

            let report = match cua_driver_core::policy::evaluate_policy_paths(
                managed_path,
                Some(user_path),
                tool_name,
                &args_value,
            ) {
                Ok(report) => report,
                Err(error) => {
                    eprintln!("cua-driver policy check: {error:#}");
                    super::exit(1);
                }
            };

            if args.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).expect("serialize policy report")
                );
            } else {
                match &report.decision {
                    cua_driver_core::policy::PolicyDecision::Allow => println!("ALLOW"),
                    cua_driver_core::policy::PolicyDecision::Deny(reason) => {
                        println!("DENY: {reason}")
                    }
                    cua_driver_core::policy::PolicyDecision::Error(message) => {
                        println!("ERROR: {message}")
                    }
                }
                if report.layer_results.len() > 1 {
                    for layer in &report.layer_results {
                        let status = match &layer.decision {
                            cua_driver_core::policy::PolicyDecision::Allow => "ALLOW".to_owned(),
                            cua_driver_core::policy::PolicyDecision::Deny(reason) => {
                                format!("DENY ({reason})")
                            }
                            cua_driver_core::policy::PolicyDecision::Error(message) => {
                                format!("ERROR ({message})")
                            }
                        };
                        println!("  {:<8} {status}", format!("{}:", layer.layer));
                    }
                }
            }

            if !report.allowed {
                super::exit(1);
            }
        }
    }
}
