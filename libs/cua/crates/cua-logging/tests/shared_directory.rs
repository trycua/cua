// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `init` in a process of its own (it reads the environment): without a place
//! of the user's own, logs go under the system's temporary directory, where
//! another user can put something first.
#![cfg(unix)]

use std::os::unix::fs::{symlink, PermissionsExt as _};

#[test]
fn logs_never_go_through_a_planted_directory() {
    let root = std::env::temp_dir().join(format!("cua-shared-logs-{}", std::process::id()));
    let (temporary, elsewhere) = (root.join("tmp"), root.join("elsewhere"));
    std::fs::create_dir_all(&temporary).unwrap();
    std::fs::create_dir_all(elsewhere.join("logs")).unwrap();
    for name in ["CUA_ENV_LOG_DIR", "XDG_STATE_HOME", "HOME"] {
        std::env::remove_var(name);
    }
    std::env::set_var("TMPDIR", &temporary);
    let shared = temporary.join("cua-spacesd");
    let written = || std::fs::read_dir(elsewhere.join("logs")).unwrap().count();

    // The first folder is a link, then the second one.
    symlink(&elsewhere, &shared).unwrap();
    assert!(cua_logging::init("client").is_err());
    assert_eq!(written(), 0);
    std::fs::remove_file(&shared).unwrap();
    std::fs::create_dir(&shared).unwrap();
    symlink(elsewhere.join("logs"), shared.join("logs")).unwrap();
    assert!(cua_logging::init("client").is_err());
    assert_eq!(written(), 0);
    std::fs::remove_file(shared.join("logs")).unwrap();

    // The user's own is used, and closed to others.
    std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o755)).unwrap();
    let guard = cua_logging::init("client").unwrap();
    assert!(guard.path().starts_with(shared.join("logs")));
    for folder in [&shared, &shared.join("logs")] {
        let mode = std::fs::metadata(folder).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700, "{}", folder.display());
    }
    // Nothing is left beside it.
    assert_eq!(std::fs::read_dir(&temporary).unwrap().count(), 1);
    drop(guard);
    let _ = std::fs::remove_dir_all(&root);
}
