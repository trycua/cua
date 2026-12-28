// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `cua cloud budget` reads in any shell, and only a person's shell changes
//! the spending caps or switches.

mod common;

use common::Home;
use serde_json::json;

const AGENT_ENV_VARS: &[&str] = &[
    "CUA_AGENT",
    "CUA_AGENT_RUN_ID",
    "CLAUDECODE",
    "CURSOR_AGENT",
    "GEMINI_CLI",
    "CODEX_SANDBOX",
];

fn clear_agent_env(h: &mut Home) {
    for k in AGENT_ENV_VARS {
        h.set(k, "");
    }
}

#[tokio::test]
async fn agent_shell_reads_budget_and_cannot_change_it() {
    let mut h = Home::new();
    clear_agent_env(&mut h);

    // A person reads the default budget and updates it.
    let initial = h
        .run(&["--embedded", "--json", "cloud", "budget"])
        .await
        .ok()
        .json();
    assert_eq!(initial["max_usd_per_hour"], json!(3.0));
    assert_eq!(initial["monthly_usd"], json!(50.0));

    let updated = h
        .run(&[
            "--embedded",
            "--json",
            "cloud",
            "budget",
            "--max-per-hour",
            "12",
            "--monthly",
            "200",
        ])
        .await
        .ok()
        .json();
    assert_eq!(updated["max_usd_per_hour"], json!(12.0));
    assert_eq!(updated["monthly_usd"], json!(200.0));

    // In an agent shell, reading still succeeds and every mutation is refused.
    for (var, val) in [
        ("CLAUDECODE", "1"),
        ("CUA_AGENT", "worker-1"),
        ("CUA_AGENT_RUN_ID", "run-1"),
    ] {
        clear_agent_env(&mut h);
        h.set(var, val);

        let read = h
            .run(&["--embedded", "--json", "cloud", "budget"])
            .await
            .ok()
            .json();
        assert_eq!(read["max_usd_per_hour"], json!(12.0));
        assert_eq!(read["monthly_usd"], json!(200.0));

        for args in [
            &["--embedded", "cloud", "budget", "--max-per-hour", "999"][..],
            &["--embedded", "cloud", "budget", "--max-per-hour", "1"][..],
            &["--embedded", "cloud", "budget", "--monthly", "500"][..],
            &["--embedded", "cloud", "budget", "--autoscale", "off"][..],
        ] {
            let out = h.run(args).await;
            assert_ne!(out.code, 0, "{var}={val} {args:?}: {out:?}");
            assert!(
                out.stderr
                    .contains("only a person can change the cloud budget"),
                "{var}={val} {args:?}: {out:?}"
            );
        }
    }

    // The policy remains what the person set.
    clear_agent_env(&mut h);
    let after = h
        .run(&["--embedded", "--json", "cloud", "budget"])
        .await
        .ok()
        .json();
    assert_eq!(after["max_usd_per_hour"], json!(12.0));
    assert_eq!(after["monthly_usd"], json!(200.0));
    assert_eq!(after["autoscale"], json!(true));
}
