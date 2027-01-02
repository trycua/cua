// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use std::process::Command;

use cua_driver_sdk::{ConfiguredDriverOptions, CuaDriver, DriverPolicy};

const PROBE_ENV: &str = "CUA_DRIVER_SDK_CONFIGURATION_PROBE";

/// Runs alone in a child process, because the environment is read once.
#[test]
fn child_configuration_probe() {
    let Ok(case) = std::env::var(PROBE_ENV) else {
        return;
    };
    let policy = DriverPolicy {
        disabled_tools: vec!["kill_app".into()],
        ..Default::default()
    };
    let created = CuaDriver::create_configured(ConfiguredDriverOptions { policy });
    match case.as_str() {
        "allowed" => {
            let driver = created.unwrap_or_else(|error| panic!("refused: {error}"));
            let runtime = tokio::runtime::Runtime::new().unwrap();
            let tools = runtime.block_on(driver.list_tools_json()).unwrap();
            assert!(tools.contains("\"list_windows\"") && !tools.contains("\"kill_app\""));
        }
        "refused" => assert!(created.is_err(), "ran without the limit it was given"),
        other => panic!("unknown probe case {other}"),
    }
}

fn run_probe(case: &str, environment: &[(&str, &str)]) {
    let mut command = Command::new(std::env::current_exe().expect("current test executable"));
    command
        .args(["--exact", "child_configuration_probe", "--nocapture"])
        .env(PROBE_ENV, case);
    for name in [
        "CUA_DRIVER_PERMISSION_MODE",
        "CUA_DRIVER_DISABLE_UNRESTRICTED",
        "CUA_DRIVER_CAPABILITY_MANIFEST_FILE",
        "CUA_DRIVER_POLICY_FILE",
        "CUA_DRIVER_MANAGED_POLICY_FILE",
    ] {
        command.env_remove(name);
    }
    let output = command
        .envs(environment.iter().copied())
        .output()
        .expect("run configuration probe");
    assert!(
        output.status.success(),
        "configuration probe {case} {environment:?} failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

#[test]
fn a_runtime_starts_only_with_limits_it_can_hold() {
    run_probe("allowed", &[]);
    run_probe("allowed", &[("CUA_DRIVER_PERMISSION_MODE", "unrestricted")]);
    // These narrowed the removed permission engine. Dropping them silently
    // would leave the driver wider open than its launcher asked for.
    run_probe("refused", &[("CUA_DRIVER_PERMISSION_MODE", "bounded")]);
    run_probe(
        "refused",
        &[("CUA_DRIVER_CAPABILITY_MANIFEST_FILE", "/m.yaml")],
    );
    run_probe("refused", &[("CUA_DRIVER_POLICY_FILE", "/missing.yaml")]);
}
