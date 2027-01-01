// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use std::process::Command;

fn run(home: &std::path::Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_cua-driver"))
        .args(args)
        .env("CUA_DRIVER_RS_HOME", home)
        .env("CUA_DRIVER_RS_TELEMETRY_ENABLED", "0")
        .output()
        .expect("run cua-driver")
}

#[test]
fn channel_cli_persists_and_reports_the_selected_channel() {
    let home = tempfile::tempdir().expect("temp home");

    let initial = run(home.path(), &["channel", "status", "--json"]);
    assert!(
        initial.status.success(),
        "{}",
        String::from_utf8_lossy(&initial.stderr)
    );
    let initial: serde_json::Value = serde_json::from_slice(&initial.stdout).expect("initial json");
    assert_eq!(initial["selected_channel"], "stable");

    let changed = run(home.path(), &["channel", "set", "nightly", "--json"]);
    assert!(
        changed.status.success(),
        "{}",
        String::from_utf8_lossy(&changed.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(home.path().join("release-channel")).expect("saved preference"),
        "nightly\n"
    );

    let status = run(home.path(), &["channel", "status", "--json"]);
    assert!(
        status.status.success(),
        "{}",
        String::from_utf8_lossy(&status.stderr)
    );
    let status: serde_json::Value = serde_json::from_slice(&status.stdout).expect("status json");
    assert_eq!(status["selected_channel"], "nightly");

    let restored = run(home.path(), &["channel", "set", "stable", "--json"]);
    assert!(
        restored.status.success(),
        "{}",
        String::from_utf8_lossy(&restored.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(home.path().join("release-channel")).expect("saved preference"),
        "stable\n"
    );
}

#[test]
fn channel_cli_fails_closed_on_invalid_saved_state() {
    let home = tempfile::tempdir().expect("temp home");
    std::fs::write(home.path().join("release-channel"), "broken\n").expect("invalid state");

    let output = run(home.path(), &["channel", "status", "--json"]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("expected `stable` or `nightly`"),
        "{stderr}"
    );
    assert!(stderr.contains("channel set stable"), "{stderr}");
}

/// The installers keep `release-channel` in `~/.cua-driver` and ignore an empty
/// `CUA_DRIVER_RS_HOME`. The CLI must use that file wherever it runs from.
#[test]
fn channel_cli_ignores_an_empty_driver_home_as_the_installers_do() {
    let user = tempfile::tempdir().expect("user home");
    // Only the other platform reads this one.
    let unused = tempfile::tempdir().expect("unused home");
    let cwd = tempfile::tempdir().expect("working directory");
    let (home, profile) = if cfg!(windows) {
        (unused.path(), user.path())
    } else {
        (user.path(), unused.path())
    };
    let run = |args: &[&str]| -> serde_json::Value {
        let output = Command::new(env!("CARGO_BIN_EXE_cua-driver"))
            .args(args)
            .current_dir(cwd.path())
            .env("CUA_DRIVER_RS_HOME", "")
            .env("HOME", home)
            .env("USERPROFILE", profile)
            .env("CUA_DRIVER_RS_TELEMETRY_ENABLED", "0")
            .output()
            .expect("run cua-driver");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stderr}");
        serde_json::from_slice(&output.stdout).expect("channel json")
    };
    let installed = user.path().join(".cua-driver").join("release-channel");
    let stray = cwd.path().join("release-channel");

    let changed = run(&["channel", "set", "nightly", "--json"]);
    assert_eq!(changed["selected_channel"], "nightly");
    assert!(
        !stray.exists(),
        "the channel was saved in the working directory"
    );
    assert_eq!(
        std::fs::read_to_string(&installed).expect("saved preference"),
        "nightly\n"
    );

    // A file of that name in the working directory is not the preference.
    std::fs::write(&stray, "stable\n").expect("stray file");
    let status = run(&["channel", "status", "--json"]);
    assert_eq!(status["selected_channel"], "nightly");
}

/// On Windows the installer uses `USERPROFILE` even when a shell sets `HOME`.
#[cfg(windows)]
#[test]
fn channel_cli_reads_the_channel_the_windows_installer_saved() {
    let home = tempfile::tempdir().expect("shell home");
    let profile = tempfile::tempdir().expect("user profile");
    let package_home = profile.path().join(".cua-driver");
    std::fs::create_dir(&package_home).expect("package home");
    std::fs::write(package_home.join("release-channel"), "nightly\n").expect("installed channel");

    let output = Command::new(env!("CARGO_BIN_EXE_cua-driver"))
        .args(["channel", "status", "--json"])
        .env_remove("CUA_DRIVER_RS_HOME")
        .env("HOME", home.path())
        .env("USERPROFILE", profile.path())
        .env("CUA_DRIVER_RS_TELEMETRY_ENABLED", "0")
        .output()
        .expect("run cua-driver");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    let status: serde_json::Value = serde_json::from_slice(&output.stdout).expect("status json");
    assert_eq!(status["selected_channel"], "nightly");
}

#[cfg(target_os = "linux")]
mod pacman {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn fixture() -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("pacman");
        // A successful imposter on PATH must never establish package ownership.
        std::fs::write(
            &path,
            "#!/bin/sh\n: > \"$HOME/fake-pacman-called\"\nexit 0\n",
        )
        .unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(root.path().join("release-channel"), "nightly\n").unwrap();
        std::fs::create_dir(root.path().join(".cua-driver")).unwrap();
        root
    }

    fn command(
        executable: &std::path::Path,
        root: &std::path::Path,
        args: &[&str],
    ) -> std::process::Output {
        Command::new(executable)
            .args(args)
            .env("PATH", root)
            .env("CUA_DRIVER_RS_HOME", root)
            .env("HOME", root)
            .env("CUA_DRIVER_RS_TELEMETRY_ENABLED", "0")
            .output()
            .unwrap()
    }

    #[test]
    fn fake_path_pacman_cannot_disable_unmanaged_channel_switching() {
        let executable = std::path::Path::new(env!("CARGO_BIN_EXE_cua-driver"));
        let root = fixture();
        let output = command(
            executable,
            root.path(),
            &["channel", "set", "stable", "--json"],
        );
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let state: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(state["selected_channel"], "stable");
        // A young cache written by this exact build is honoured; the cache is
        // bound to the build that wrote it, so seed it as such.
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        std::fs::write(
            root.path().join(".cua-driver/version_check.json"),
            serde_json::json!({
                "latest_version": "999.0.0",
                "channel": "stable",
                "last_checked_unix": now,
                "checked_by_version": env!("CARGO_PKG_VERSION"),
            })
            .to_string(),
        )
        .unwrap();
        let output = command(executable, root.path(), &["check-update", "--json"]);
        assert!(output.status.success());
        let state: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(state["update_available"], true);
        assert_eq!(state["cache_hit"], true);
        assert_eq!(state["latest_version"], "999.0.0");
        assert!(state["error"].is_null());
        assert!(!root.path().join("fake-pacman-called").exists());
    }
}
