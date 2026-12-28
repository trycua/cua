// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Shared by the listener tests.

use std::fs::File;
use std::sync::Arc;

use crate::presence::PresenceHub;
use crate::ws::WsDaemon;

/// Runs `test` alone in a child process when this is not that child. `true`
/// in the child: go on, the whole process is yours.
pub(crate) fn in_own_process(test: &str) -> bool {
    const CHILD: &str = "CUA_SPACESD_TEST_CHILD";
    if std::env::var_os(CHILD).is_some() {
        return true;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([test, "--exact", "--nocapture"])
        .env(CHILD, "1")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && text.contains("1 passed"),
        "{text}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    false
}

/// Uses up this process's file descriptors until the result is dropped.
pub(crate) fn take_all_descriptors() -> Vec<File> {
    let limit = libc::rlimit {
        rlim_cur: 128,
        rlim_max: 128,
    };
    // SAFETY: a plain setrlimit call on a local struct.
    assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) }, 0);
    let mut taken = Vec::new();
    while let Ok(file) = File::open("/dev/null") {
        taken.push(file);
    }
    assert!(!taken.is_empty());
    taken
}

/// A daemon over the fixture runtime, with real presence.
pub(crate) fn daemon(token: Option<&str>) -> Arc<WsDaemon> {
    let bundle = cua_spacesd_desktop::CuaProviderBundle::new().unwrap();
    Arc::new(WsDaemon {
        runtime: crate::tests::fixture_runtime(),
        presence: Arc::new(PresenceHub::new(
            bundle.presence.clone(),
            bundle.launcher.clone(),
            Vec::new(),
        )),
        token: token.map(str::to_owned),
    })
}
