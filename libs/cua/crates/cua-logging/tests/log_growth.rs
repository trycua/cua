// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `init` in a process of its own (the subscriber is global): the logs of a
//! process that never restarts stay under the size cap.

const CAP: u64 = 100 * 1024 * 1024;

#[test]
fn a_running_process_keeps_its_logs_under_the_cap() {
    let directory = std::env::temp_dir().join(format!("cua-log-growth-{}", std::process::id()));
    std::env::set_var("CUA_ENV_LOG_DIR", &directory);
    let guard = cua_logging::init("client").unwrap();
    let line = "x".repeat(64 * 1024);
    for _ in 0..(CAP + CAP / 4) / line.len() as u64 {
        tracing::info!("{line}");
    }
    tracing::info!("the newest line");
    drop(guard);

    let logs: Vec<_> = std::fs::read_dir(&directory)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    let total: u64 = logs.iter().map(|p| p.metadata().unwrap().len()).sum();
    assert!(total <= CAP, "{total} bytes in {} files", logs.len());
    assert!(total > CAP / 2, "recent lines are kept: {total} bytes");
    assert!(
        logs.iter().any(|p| std::fs::read_to_string(p)
            .unwrap()
            .contains("the newest line")),
        "the newest line is kept"
    );
    let _ = std::fs::remove_dir_all(&directory);
}
