// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! An ordinary `cua` command builds no HTTPS client: each build reads the
//! operating system's trusted roots, which on macOS cost ten times the rest
//! of a short command.
#![cfg(unix)]

mod common;

use common::{FakeHttp, Home, Out};
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::time::Duration;

/// `SSL_CERT_FILE` as a named pipe: a process that reads the roots waits
/// there until [`Roots::release`] opens the other end.
struct Roots(PathBuf);

impl Roots {
    fn watch(h: &mut Home) -> Self {
        let path = h.dir.path().join("roots.fifo");
        let made = std::process::Command::new("mkfifo")
            .arg(&path)
            .status()
            .unwrap();
        assert!(made.success());
        h.set("SSL_CERT_FILE", path.display().to_string());
        Self(path)
    }

    /// Lets a waiting reader go on, with no roots; whether there was one.
    fn release(&self) -> bool {
        std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&self.0)
            .is_ok()
    }

    /// Runs `cua <args>`; whether it read the roots.
    async fn run(&self, h: &Home, args: &[&str]) -> (Out, bool) {
        let run = h.run(args);
        tokio::pin!(run);
        let mut read = false;
        loop {
            tokio::select! {
                out = &mut run => return (out, read),
                _ = tokio::time::sleep(Duration::from_millis(2)) => read |= self.release(),
            }
        }
    }
}

/// A home with a daemon, where `cua` starts as an installed one does: usage
/// data on, and not a test process, which leaves the phone transport out.
async fn installed() -> (Home, cua_daemon::server::DaemonHandle) {
    let mut h = Home::new();
    let runtime = cua_daemon::Runtime::new(cua_daemon::RuntimeConfig {
        state_dir: Some(h.dir.path().join("sandboxes")),
        spaces_home: Some(h.dir.path().join("spaces")),
        ..Default::default()
    })
    .unwrap();
    let daemon = cua_daemon::server::start(
        runtime,
        cua_daemon::server::ServerConfig {
            socket_path: None,
            loopback: Some("127.0.0.1:0".parse().unwrap()),
            token: "fixture".into(),
            discovery_path: None,
            bridge_ticket_ttl: Duration::from_secs(30),
        },
    )
    .await
    .unwrap();
    h.set("CUA_DAEMON", daemon.loopback_url.clone().unwrap())
        .set("CUA_DAEMON_TOKEN", "fixture")
        .set("CUA_TELEMETRY", "1")
        .set("CUA_TEST", "0")
        .set("NEXTEST", "0");
    (h, daemon)
}

#[tokio::test]
async fn an_ordinary_command_does_not_read_the_trusted_roots() {
    let (mut h, _daemon) = installed().await;
    let roots = Roots::watch(&mut h);
    for (args, code) in [
        (&["--version"][..], 0),
        (&["auth", "status"], 1),
        (&["sandbox", "ls"], 0),
    ] {
        let (out, read) = roots.run(&h, args).await;
        assert_eq!(out.code, code, "{args:?}: {out:?}");
        assert!(!read, "{args:?} read the trusted roots");
    }
}

/// CUA-1881: the signed-in account's usage-data check does need a client. A
/// command that ends before it has one leaves the check due, and once made
/// it costs the next commands nothing.
#[tokio::test]
async fn a_due_account_check_outlives_a_short_command_and_is_made_once() {
    let api = FakeHttp::start(|_| (200, serde_json::json!({}))).await;
    let (mut h, _daemon) = installed().await;
    let roots = Roots::watch(&mut h);
    h.set("CUA_SPACES_API_URL", &api.url);
    std::fs::create_dir_all(h.cua_home()).unwrap();
    std::fs::write(
        h.cua_home().join("credentials.json"),
        serde_json::json!({
            "access_token": "token",
            "expires_at": "2999-01-01T00:00:00Z",
            "token_type": "Bearer",
        })
        .to_string(),
    )
    .unwrap();
    let checked = h.cua_home().join("telemetry/account_checked");

    h.run(&["sandbox", "ls"]).await.ok();
    assert!(!checked.exists(), "recorded a check that was never made");

    let mut mcp = h.spawn(&["mcp"]);
    tokio::time::timeout(Duration::from_secs(60), async {
        while api.requests().is_empty() {
            roots.release();
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the due check was not made");
    drop(mcp.stdin.take());
    mcp.wait().await.unwrap();
    assert!(checked.exists());

    let (out, read) = roots.run(&h, &["sandbox", "ls"]).await;
    out.ok();
    assert!(!read, "a check that is not due read the trusted roots");
    let asked: Vec<String> = api.requests().into_iter().map(|r| r.path).collect();
    assert_eq!(asked, ["/v1/me"]);
}
