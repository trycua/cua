// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `init` in a process of its own (the subscriber and the panic hook are
//! global): only the user can read what it writes.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt as _;

#[test]
fn only_the_user_can_read_the_logs() {
    let directory = std::env::temp_dir().join(format!("cua-log-privacy-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let old = directory.join("client.log.2020-01-01");
    let unrelated = directory.join("keep.txt");
    for path in [&old, &unrelated] {
        std::fs::write(path, b"x").unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644)).unwrap();
    }
    std::env::set_var("CUA_ENV_LOG_DIR", &directory);
    let guard = cua_logging::init("client").unwrap();
    let _ = std::panic::catch_unwind(|| panic!("recorded"));
    let panic_log = guard.path().to_path_buf();
    drop(guard);

    let mode = |path: &std::path::Path| path.metadata().unwrap().permissions().mode() & 0o777;
    let logs: Vec<_> = std::fs::read_dir(&directory)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| *path != unrelated)
        .collect();
    assert!(logs.contains(&old) && logs.contains(&panic_log) && logs.len() == 3);
    for path in &logs {
        assert_eq!(mode(path), 0o600, "{}", path.display());
    }
    assert_eq!(mode(&unrelated), 0o644, "not a log of this component");
    let _ = std::fs::remove_dir_all(&directory);
}
