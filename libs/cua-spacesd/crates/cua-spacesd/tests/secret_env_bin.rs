// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The real binary with every secret in its environment: a program it starts
//! gets none of them, and a restart still has them all. The program is the
//! host's `cua` CLI, which a host in direct mode starts by itself at start-up;
//! here a script that notes its environment. Loopback only, no desktop.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use cua_proto::env::v1::*;
use cua_spacesd_client::{ConnectOptions, SpacesdClient};

const BOOT_TOKEN: &str = "boot-0123456789abcdef0123456789";
const ROTATED_TOKEN: &str = "rotated-0123456789abcdef0123456789";
const SECRETS: [&str; 7] = [
    "CUA_ENV_TOKEN",
    "CUA_SPACESD_TOKEN",
    "CUA_GUESTD_TOKEN",
    "CUA_RELAY_TOKEN",
    "CUA_ENV_LOGIN_KEYCHAIN_PW",
    "CUA_SPACESD_LOGIN_KEYCHAIN_PW",
    "CUA_GUESTD_LOGIN_KEYCHAIN_PW",
];

struct Kill(Child);
impl Drop for Kill {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The environment the script noted, once it ran.
async fn noted(path: &Path) -> String {
    let end = Instant::now() + Duration::from_secs(20);
    loop {
        if let Ok(env) = std::fs::read_to_string(path) {
            std::fs::remove_file(path).unwrap();
            return env;
        }
        assert!(Instant::now() < end, "the cua CLI was never started");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn assert_no_secret(env: &str) {
    assert!(env.contains("KEPT=yes"), "{env}");
    for name in SECRETS {
        assert!(!env.contains(&format!("{name}=")), "{name} was inherited");
    }
}

/// A client whose `token` is accepted, retried while the daemon starts.
async fn accepted(url: &str, token: &str) -> SpacesdClient {
    let end = Instant::now() + Duration::from_secs(20);
    loop {
        let options = ConnectOptions::parse(url)
            .unwrap()
            .probe(false)
            .token(token);
        let error = match SpacesdClient::connect(options).await {
            Ok(client) => match client.system().health(HealthRequest {}).await {
                Ok(_) => return client,
                Err(error) => error.to_string(),
            },
            Err(error) => error.to_string(),
        };
        assert!(Instant::now() < end, "{token} was not accepted: {error}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn started_programs_get_no_secret_and_a_restart_keeps_them() {
    let dir = tempfile::tempdir().unwrap();
    let seen = dir.path().join("seen");
    let cua = dir.path().join("cua");
    let script = format!(
        "#!/bin/sh\nenv > '{0}.tmp'\nmv '{0}.tmp' '{0}'\n",
        seen.display()
    );
    std::fs::write(&cua, script).unwrap();
    std::fs::set_permissions(&cua, std::fs::Permissions::from_mode(0o755)).unwrap();
    let policy = dir.path().join("host.json");
    let daemon = serde_json::json!({
        "socket": dir.path().join("cua.sock"),
        "cua_home": dir.path(),
        "cua_bin": cua,
    });
    let direct = serde_json::json!({
        "provide_spaces": true,
        "direct": {},
        "spaces_daemon": daemon,
    });
    std::fs::write(&policy, direct.to_string()).unwrap();

    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let mut command = Command::new(env!("CARGO_BIN_EXE_cua-spacesd"));
    command
        .args(["serve", "--no-desktop", "--no-driver", "--no-mcp"])
        .args(["--quic-port", "0"])
        .arg("--listen")
        .arg(format!("127.0.0.1:{port}"))
        .arg("--data-dir")
        .arg(dir.path().join("data"))
        .arg("--direct-host-policy")
        .arg(&policy)
        .env("HOME", dir.path())
        .env("CUA_ENV_LOG", "warn")
        .env("CUA_SPACESD_EMBEDDED_DRIVER", "0")
        .env("KEPT", "yes")
        .stdout(Stdio::null());
    for name in SECRETS {
        command.env(name, BOOT_TOKEN);
    }
    let _daemon = Kill(command.spawn().unwrap());
    let url = format!("http://127.0.0.1:{port}");

    let client = accepted(&url, BOOT_TOKEN).await;
    assert_no_secret(&noted(&seen).await);

    let rotate = InitRequest {
        token: ROTATED_TOKEN.into(),
        ..Default::default()
    };
    client.system().init(rotate).await.unwrap();
    let client = accepted(&url, ROTATED_TOKEN).await;
    let restart = ShutdownRequest {
        mode: ShutdownMode::DriverRestart as i32,
        ..Default::default()
    };
    client.system().shutdown(restart).await.unwrap();

    // Noted again only by the restarted daemon.
    assert_no_secret(&noted(&seen).await);
    accepted(&url, ROTATED_TOKEN).await;
}
