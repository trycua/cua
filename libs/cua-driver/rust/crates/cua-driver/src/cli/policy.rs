// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `cua-driver policy`: offline permission policy validation and dry-run
//! tool-call evaluation. Never contacts a daemon and never reads the policies
//! this process is configured with.

use cua_driver_core::policy::{evaluate_policy_files, PolicyDecision, PolicyFile, RuleCounts};

use super::args::{PolicyCheckArgs, PolicyCommand};

pub(super) fn run(command: PolicyCommand) {
    match command {
        PolicyCommand::Check(args) => run_check(args),
    }
}

fn fail(code: i32, message: &str) -> ! {
    eprintln!("cua-driver policy check: {message}");
    super::exit(code)
}

fn run_check(args: PolicyCheckArgs) {
    let call = args.tool.map(|tool| {
        let raw = args.args.as_deref().unwrap_or("{}");
        match serde_json::from_str::<serde_json::Value>(raw) {
            Ok(value) if value.is_object() => (tool, value),
            Ok(_) => fail(64, "`--args` must be a JSON object"),
            Err(error) => fail(64, &format!("invalid JSON in `--args`: {error}")),
        }
    });
    let mut paths = vec![("user", args.policy_file)];
    if let Some(managed) = args.managed {
        paths.insert(0, ("managed", managed));
    }
    let files: Vec<PolicyFile> = paths
        .iter()
        .map(|(layer, path)| {
            PolicyFile::load(layer, path)
                .unwrap_or_else(|error| fail(1, &format!("{layer} policy: {error}")))
        })
        .collect();

    let Some((tool, tool_args)) = call else {
        if args.json {
            let report = serde_json::json!({ "status": "valid", "layers": files });
            super::print_json(&report, true);
        } else {
            files.iter().for_each(print_summary);
        }
        return;
    };
    let report = evaluate_policy_files(&files, &tool, &tool_args);
    if args.json {
        let report = serde_json::to_value(&report).expect("a policy report serializes");
        super::print_json(&report, true);
    } else {
        println!("{}", describe(&report.decision));
        if report.layer_results.len() > 1 {
            for layer in &report.layer_results {
                let name = format!("{}:", layer.layer);
                println!("  {name:<8} {}", describe(&layer.decision));
            }
        }
    }
    if !report.allowed {
        super::exit(1);
    }
}

fn print_summary(file: &PolicyFile) {
    println!("VALID {} policy (sha256: {})", file.layer, file.sha256);
    for (name, RuleCounts { tools, rules }) in [
        ("allow", file.allow),
        ("ask", file.ask),
        ("deny", file.deny),
    ] {
        println!("  {:<6} {tools} tools, {rules} rules", format!("{name}:"));
    }
}

fn describe(decision: &PolicyDecision) -> String {
    match decision {
        PolicyDecision::Allow => "ALLOW".into(),
        PolicyDecision::Ask => "ASK".into(),
        PolicyDecision::Deny(reason) => format!("DENY: {reason}"),
    }
}
