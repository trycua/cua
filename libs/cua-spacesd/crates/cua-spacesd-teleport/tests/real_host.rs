// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The real host against real processes. They are only ever `/bin/sh` running
//! what is written here: nothing of the machine is looked at or changed. What
//! depends on spacesd's environment runs in a child copy of this binary.

#![cfg(unix)]

use std::io::ErrorKind;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use cua_spacesd_teleport::host::secrets;
#[cfg(target_os = "macos")]
use cua_spacesd_teleport::{keychain::keep_cua_keychain_unlocked, FakeHost};
use cua_spacesd_teleport::{EffectKind, HostCommand, HostEffects, RealHost};

fn sh(kind: EffectKind, script: &str) -> HostCommand {
    HostCommand::new(kind, "/bin/sh").args(["-c", script])
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < end, "{what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Runs the helper test `name` in a child copy with `env`; returns what it
/// printed.
fn child_copy(name: &str, env: &[(&str, &str)]) -> String {
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture", "--test-threads=1"])
        .env_remove("CUA_NO_UI")
        .env_remove("CUA_ENV_TEST_SANDBOX")
        .env("REAL_HOST_HELPER", "1")
        .envs(env.iter().copied())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&[out.stdout, out.stderr].concat()).into_owned();
    assert!(out.status.success(), "{said}");
    said
}

fn is_helper() -> bool {
    std::env::var_os("REAL_HOST_HELPER").is_some()
}

/// Runs `body` directly unless CI set `CUA_ENV_TEST_SANDBOX=1`, in which case
/// it re-invokes this test in an isolated child process with that variable removed.
fn run_outside_sandbox(name: &str, body: impl FnOnce()) {
    if std::env::var_os("CUA_ENV_TEST_SANDBOX").is_none() || is_helper() {
        body();
    } else {
        child_copy(name, &[]);
    }
}

const SECRETS: [&str; 7] = [
    "CUA_ENV_TOKEN",
    "CUA_SPACESD_TOKEN",
    "CUA_GUESTD_TOKEN",
    "CUA_RELAY_TOKEN",
    "CUA_ENV_LOGIN_KEYCHAIN_PW",
    "CUA_SPACESD_LOGIN_KEYCHAIN_PW",
    "CUA_GUESTD_LOGIN_KEYCHAIN_PW",
];

#[test]
fn helper_start_programs_that_note_their_environment() {
    if !is_helper() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    for how in ["run", "spawn"] {
        let seen = dir.path().join(how);
        let script = format!("env > {0}.tmp; mv {0}.tmp {0}", seen.display());
        if how == "run" {
            let command = sh(EffectKind::CodeSignInspect, &script);
            RealHost.run(&command).unwrap();
        } else {
            let command = sh(EffectKind::AppLaunch, &script);
            RealHost.spawn(&command).unwrap();
        }
        wait_for("the program never ran", || seen.exists());
        let env = std::fs::read_to_string(&seen).unwrap();
        assert!(env.contains("KEPT=yes"), "{how}");
        for name in SECRETS {
            assert!(!env.contains(&format!("{name}=")), "{how}: {name}");
        }
    }
}

/// The Space's token would otherwise be in the environment of the imported
/// app and everything it starts.
#[test]
fn started_programs_do_not_inherit_spacesds_secrets() {
    let mut env = vec![("KEPT", "yes")];
    env.extend(SECRETS.map(|name| (name, "secret")));
    child_copy("helper_start_programs_that_note_their_environment", &env);
}

#[test]
fn helper_take_the_secrets() {
    if !is_helper() {
        return;
    }
    secrets::take();
    // A program started with no thought for the secrets.
    let out = Command::new("/usr/bin/env").output().unwrap();
    let env = String::from_utf8(out.stdout).unwrap();
    assert!(env.contains("KEPT=yes"));
    for name in SECRETS {
        assert!(!env.contains(&format!("{name}=")), "{name}");
        assert_eq!(secrets::get(name).as_deref(), Some("secret"), "{name}");
    }
    secrets::set("CUA_ENV_TOKEN", "rotated");
    let held = secrets::held();
    assert_eq!(held.len(), SECRETS.len());
    assert_eq!(held["CUA_ENV_TOKEN"], "rotated");
    assert_eq!(held["CUA_RELAY_TOKEN"], "secret");
}

#[test]
fn taken_secrets_are_kept_but_not_inherited() {
    let mut env = vec![("KEPT", "yes")];
    env.extend(SECRETS.map(|name| (name, "secret")));
    child_copy("helper_take_the_secrets", &env);
}

/// The daemon opens its keychain with the configured password after it moved
/// that password out of its environment.
#[cfg(target_os = "macos")]
#[test]
fn helper_open_the_keychain_with_a_taken_password() {
    if !is_helper() {
        return;
    }
    secrets::take();
    let home = tempfile::tempdir().unwrap();
    let keychains = home.path().join("Library/Keychains");
    std::fs::create_dir_all(&keychains).unwrap();
    std::fs::write(keychains.join("cua.keychain-db"), "").unwrap();
    let host = FakeHost::new().with_home(home.path());
    keep_cua_keychain_unlocked(&host);
    let first = host.calls().remove(0);
    assert_eq!(first.args[..3], ["unlock-keychain", "-p", "secret"]);
}

#[cfg(target_os = "macos")]
#[test]
fn a_taken_password_still_opens_the_keychain() {
    let env = [("CUA_ENV_LOGIN_KEYCHAIN_PW", "secret")];
    child_copy("helper_open_the_keychain_with_a_taken_password", &env);
}

#[test]
fn helper_launch_without_ui() {
    if !is_helper() {
        return;
    }
    let launch = sh(EffectKind::AppLaunch, "exit 0");
    let refused = RealHost.spawn(&launch).expect_err("spawn");
    assert_eq!(refused.kind(), ErrorKind::PermissionDenied);
    let refused = RealHost.run(&launch).expect_err("run");
    assert_eq!(refused.kind(), ErrorKind::PermissionDenied);
    let lookup = sh(EffectKind::ProcessLookup, "exit 0");
    assert!(RealHost.run(&lookup).is_ok());
}

/// macOS launches an app with a command that is run, not spawned.
#[test]
fn no_ui_refuses_a_launch_however_it_is_made() {
    child_copy("helper_launch_without_ui", &[("CUA_NO_UI", "1")]);
}

#[test]
fn helper_launch_a_chatty_app() {
    if !is_helper() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let done = dir.path().join("done");
    let script = format!("echo said; echo said >&2; : > {}", done.display());
    let command = sh(EffectKind::AppLaunch, &script);
    RealHost.spawn(&command).unwrap();
    wait_for("the app never ran", || done.exists());
}

#[test]
fn a_launched_app_does_not_write_into_spacesds_log() {
    let log = child_copy("helper_launch_a_chatty_app", &[]);
    assert!(!log.contains("said"), "{log}");
}

#[test]
fn a_launched_app_that_exits_is_reaped() {
    run_outside_sandbox("a_launched_app_that_exits_is_reaped", || {
        let command = sh(EffectKind::AppLaunch, "exit 0");
        let pid = RealHost.spawn(&command).unwrap();
        // SAFETY: signal 0 only asks whether the process, a child of this one
        // until it is reaped, is there.
        wait_for("the app stayed a zombie", || unsafe {
            libc::kill(pid as libc::pid_t, 0) != 0
        });
    });
}

/// A process the command leaves behind keeps its pipes open.
#[test]
fn a_command_is_done_when_it_exits_not_when_its_pipes_close() {
    run_outside_sandbox(
        "a_command_is_done_when_it_exits_not_when_its_pipes_close",
        || {
            let start = Instant::now();
            let command =
                sh(EffectKind::ProcessLookup, "sleep 6 & echo out").stdin(vec![0; 1 << 20]);
            let out = RealHost.run(&command).unwrap();
            assert!(out.success);
            assert_eq!(out.stdout, b"out\n");
            let took = start.elapsed();
            assert!(took < Duration::from_secs(5), "{took:?}");
        },
    );
}

#[test]
fn captured_output_is_bounded_and_the_child_never_blocks() {
    run_outside_sandbox(
        "captured_output_is_bounded_and_the_child_never_blocks",
        || {
            let command = sh(
                EffectKind::ProcessLookup,
                "head -c 5000000 /dev/zero; echo end >&2",
            );
            let out = RealHost.run(&command).unwrap();
            assert!(out.success);
            assert_eq!(out.stderr, b"end\n");
            assert_eq!(out.stdout.len(), 1024 * 1024);
        },
    );
}

#[test]
fn a_command_that_overruns_its_deadline_is_killed() {
    run_outside_sandbox("a_command_that_overruns_its_deadline_is_killed", || {
        let command = sh(EffectKind::ProcessLookup, "exec sleep 30");
        let start = Instant::now();
        let error = RealHost
            .run(&command.timeout(Duration::from_millis(200)))
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::TimedOut);
        assert!(start.elapsed() < Duration::from_secs(10));
    });
}
