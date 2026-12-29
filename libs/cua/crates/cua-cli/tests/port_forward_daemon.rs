// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `cua sb port-forward` in daemon mode detects when the daemon stops or
//! restarts, reports disconnect and reconnect on stderr, keeps the same local
//! address working once a replacement daemon is back (including when loopback
//! port/token rotate), exits cleanly when the target sandbox is gone or on
//! Ctrl-C/SIGTERM, and leaves `--embedded` forwards untouched.

mod common;

use common::Home;
use cua_daemon::{
    Runtime, RuntimeConfig, fixtures,
    server::{self, DaemonHandle, ServerConfig},
};
use serde_json::Value;
use std::time::Duration;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, Lines},
    net::{TcpListener, TcpStream},
    process::{Child, ChildStdout},
    sync::mpsc,
};

/// Unix: socket only. Windows has no Unix-socket listener, so the daemon
/// needs its loopback listener there.
const LOOPBACK: &str = if cfg!(unix) { "off" } else { "127.0.0.1:0" };

struct ForwardProc {
    child: Child,
    stdout: Lines<BufReader<ChildStdout>>,
    stderr_rx: mpsc::UnboundedReceiver<String>,
    stderr_log: String,
    local_addr: String,
}

impl ForwardProc {
    async fn spawn(h: &Home, args: &[&str]) -> Self {
        let mut child = h.spawn(args);
        let stdout = BufReader::new(child.stdout.take().unwrap()).lines();
        let stderr = BufReader::new(child.stderr.take().unwrap());
        let (tx, stderr_rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let mut lines = stderr.lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let mut proc = Self {
            child,
            stdout,
            stderr_rx,
            stderr_log: String::new(),
            local_addr: String::new(),
        };
        proc.local_addr = proc.read_local_addr().await;
        proc
    }

    async fn read_local_addr(&mut self) -> String {
        for _ in 0..20 {
            let line = tokio::time::timeout(Duration::from_secs(30), self.stdout.next_line())
                .await
                .unwrap_or_else(|_| {
                    self.drain_stderr();
                    panic!("port-forward printed nothing; stderr:\n{}", self.stderr_log)
                })
                .unwrap()
                .unwrap_or_else(|| {
                    self.drain_stderr();
                    panic!("port-forward exited early; stderr:\n{}", self.stderr_log)
                });
            if let Ok(v) = serde_json::from_str::<Value>(&line)
                && let Some(a) = v["local_addr"].as_str()
            {
                return a.to_string();
            }
        }
        self.drain_stderr();
        panic!(
            "no local_addr from port-forward; stderr:\n{}",
            self.stderr_log
        );
    }

    fn drain_stderr(&mut self) {
        while let Ok(line) = self.stderr_rx.try_recv() {
            self.stderr_log.push_str(&line);
            self.stderr_log.push('\n');
        }
    }

    async fn wait_stderr(&mut self, needle: &str, timeout: Duration) {
        self.wait_stderr_count(needle, 1, timeout).await;
    }

    async fn wait_stderr_count(&mut self, needle: &str, count: usize, timeout: Duration) {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            self.drain_stderr();
            if self.stderr_log.matches(needle).count() >= count {
                return;
            }
            let Some(rem) = deadline.checked_duration_since(tokio::time::Instant::now()) else {
                panic!(
                    "timed out waiting for {needle:?} on stderr; got:\n{}",
                    self.stderr_log
                );
            };
            match tokio::time::timeout(rem, self.stderr_rx.recv()).await {
                Ok(Some(line)) => {
                    self.stderr_log.push_str(&line);
                    self.stderr_log.push('\n');
                }
                Ok(None) => {
                    panic!("stderr closed before {needle:?}; got:\n{}", self.stderr_log);
                }
                Err(_) => {}
            }
        }
    }

    async fn wait_exit(&mut self, timeout: Duration) -> std::process::ExitStatus {
        let status = tokio::time::timeout(timeout, self.child.wait())
            .await
            .unwrap_or_else(|_| {
                self.drain_stderr();
                panic!("port-forward did not exit; stderr:\n{}", self.stderr_log)
            })
            .unwrap();
        // Give the stderr reader task a moment to flush any trailing lines.
        let _ = tokio::time::timeout(Duration::from_millis(200), async {
            while let Some(line) = self.stderr_rx.recv().await {
                self.stderr_log.push_str(&line);
                self.stderr_log.push('\n');
            }
        })
        .await;
        status
    }
}

async fn echo_server() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = listener.accept().await {
            tokio::spawn(async move {
                let (mut r, mut w) = s.split();
                let _ = tokio::io::copy(&mut r, &mut w).await;
            });
        }
    });
    port
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

async fn echo_through(addr: &str, byte: u8) -> Vec<u8> {
    let mut c = TcpStream::connect(addr).await.unwrap();
    c.write_all(&[byte; 1024]).await.unwrap();
    let mut got = vec![0u8; 1024];
    tokio::time::timeout(Duration::from_secs(10), c.read_exact(&mut got))
        .await
        .expect("echo timed out")
        .unwrap();
    got
}

async fn assert_connect_fails_fast(addr: &str) {
    let res = tokio::time::timeout(Duration::from_secs(2), async {
        match TcpStream::connect(addr).await {
            Err(_) => true,
            Ok(mut s) => {
                let _ = s.write_all(b"ping").await;
                let mut buf = [0u8; 16];
                matches!(s.read(&mut buf).await, Ok(0) | Err(_))
            }
        }
    })
    .await
    .expect("connection hung while daemon was stopped");
    assert!(
        res,
        "connection unexpectedly returned bytes while disconnected"
    );
}

async fn register_direct(h: &Home, env_url: &str, name: &str) {
    let on = format!("direct:{env_url}");
    h.run(&[
        "--json", "sb", "create", "--on", &on, "--token", "t", "--name", name,
    ])
    .await
    .ok();
}

async fn start_loopback_server(h: &Home, token: &str) -> DaemonHandle {
    let cua_home = h.cua_home();
    let runtime = Runtime::new(RuntimeConfig {
        state_dir: Some(cua_home.join("sandboxes")),
        spaces_home: Some(cua_home.clone()),
        ..Default::default()
    })
    .unwrap();
    server::start(
        runtime,
        ServerConfig {
            socket_path: None,
            loopback: Some("127.0.0.1:0".parse().unwrap()),
            token: token.into(),
            discovery_path: Some(cua_home.join("daemon.json")),
            bridge_ticket_ttl: Duration::from_secs(30),
        },
    )
    .await
    .unwrap()
}

#[cfg(unix)]
fn send_signal(pid: u32, sig: libc::c_int) {
    // SAFETY: signals this test's own spawned child process.
    assert_eq!(unsafe { libc::kill(pid as libc::pid_t, sig) }, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconnects_after_daemon_restart_with_explicit_local_port() {
    let env = fixtures::start_env(Some("t"), None).await;
    env.mock
        .state
        .advertise(&[cua_spacesd_client::tunnel::TUNNEL_FORWARD_FEATURE]);
    let echo = echo_server().await;
    let local_port = free_port();

    let mut h = Home::new();
    h.set("CUA_DAEMON_NO_RELAY", "1");
    h.run(&["daemon", "start", "--loopback", LOOPBACK])
        .await
        .ok();
    register_direct(&h, &env.url, "dev").await;

    let spec = format!("{echo}:{local_port}");
    let mut pf = ForwardProc::spawn(&h, &["--json", "sb", "port-forward", "dev", &spec]).await;
    assert_eq!(pf.local_addr, format!("127.0.0.1:{local_port}"));
    assert_eq!(echo_through(&pf.local_addr, b'a').await, vec![b'a'; 1024]);

    h.run(&["daemon", "stop"]).await.ok();
    pf.wait_stderr("Lost connection to the cua daemon", Duration::from_secs(10))
        .await;
    assert!(
        pf.child.try_wait().unwrap().is_none(),
        "port-forward should stay alive waiting to reconnect"
    );
    assert_connect_fails_fast(&pf.local_addr).await;

    h.run(&["daemon", "start", "--loopback", LOOPBACK])
        .await
        .ok();
    pf.wait_stderr("Reconnected to the cua daemon", Duration::from_secs(15))
        .await;
    assert_eq!(echo_through(&pf.local_addr, b'b').await, vec![b'b'; 1024]);

    let listen = pf.local_addr.clone();
    #[cfg(unix)]
    {
        send_signal(pf.child.id().unwrap(), libc::SIGTERM);
        let status = pf.wait_exit(Duration::from_secs(10)).await;
        assert!(status.success(), "{status:?}\n{}", pf.stderr_log);
        let _rebound = TcpListener::bind(&listen).await.unwrap();
    }
    #[cfg(not(unix))]
    {
        let _ = listen;
        let _ = pf.child.kill().await;
    }

    h.run(&["daemon", "stop"]).await.ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconnects_after_daemon_restart_without_local_port() {
    let env = fixtures::start_env(Some("t"), None).await;
    env.mock
        .state
        .advertise(&[cua_spacesd_client::tunnel::TUNNEL_FORWARD_FEATURE]);
    let echo = echo_server().await;

    let mut h = Home::new();
    h.set("CUA_DAEMON_NO_RELAY", "1");
    h.run(&["daemon", "start", "--loopback", LOOPBACK])
        .await
        .ok();
    register_direct(&h, &env.url, "dev").await;

    let spec = echo.to_string();
    let mut pf = ForwardProc::spawn(&h, &["--json", "sb", "port-forward", "dev", &spec]).await;
    let stable_addr = pf.local_addr.clone();
    assert_eq!(echo_through(&stable_addr, b'x').await, vec![b'x'; 1024]);

    h.run(&["daemon", "stop"]).await.ok();
    pf.wait_stderr("Lost connection to the cua daemon", Duration::from_secs(10))
        .await;

    h.run(&["daemon", "start", "--loopback", LOOPBACK])
        .await
        .ok();
    pf.wait_stderr("Reconnected to the cua daemon", Duration::from_secs(15))
        .await;
    // Without `:LOCAL`, the CLI's own loopback port must remain usable.
    assert_eq!(echo_through(&stable_addr, b'y').await, vec![b'y'; 1024]);

    let _ = pf.child.kill().await;
    h.run(&["daemon", "stop"]).await.ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exits_cleanly_when_sandbox_is_removed_before_daemon_restart() {
    let env = fixtures::start_env(Some("t"), None).await;
    env.mock
        .state
        .advertise(&[cua_spacesd_client::tunnel::TUNNEL_FORWARD_FEATURE]);
    let echo = echo_server().await;
    let local_port = free_port();

    let mut h = Home::new();
    h.set("CUA_DAEMON_NO_RELAY", "1");
    h.run(&["daemon", "start", "--loopback", LOOPBACK])
        .await
        .ok();
    register_direct(&h, &env.url, "dev").await;

    let spec = format!("{echo}:{local_port}");
    let mut pf = ForwardProc::spawn(&h, &["--json", "sb", "port-forward", "dev", &spec]).await;
    assert_eq!(echo_through(&pf.local_addr, b'k').await, vec![b'k'; 1024]);

    h.run(&["daemon", "stop"]).await.ok();
    pf.wait_stderr("Lost connection to the cua daemon", Duration::from_secs(10))
        .await;

    h.run(&["--embedded", "sb", "rm", "dev", "--force"])
        .await
        .ok();
    h.run(&["daemon", "start", "--loopback", LOOPBACK])
        .await
        .ok();

    let status = pf.wait_exit(Duration::from_secs(15)).await;
    assert_eq!(status.code(), Some(3), "stderr:\n{}", pf.stderr_log);
    assert!(
        pf.stderr_log.to_ascii_lowercase().contains("not found"),
        "stderr:\n{}",
        pf.stderr_log
    );
    let _rebound = TcpListener::bind(&pf.local_addr).await.unwrap();

    h.run(&["daemon", "stop"]).await.ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconnects_when_loopback_daemon_changes_port_and_token() {
    let env = fixtures::start_env(Some("t"), None).await;
    env.mock
        .state
        .advertise(&[cua_spacesd_client::tunnel::TUNNEL_FORWARD_FEATURE]);
    let echo = echo_server().await;
    let local_port = free_port();

    let mut h = Home::new();
    h.set("CUA_DAEMON_NO_RELAY", "1");
    let first = start_loopback_server(&h, "tok-first").await;
    let first_url = first.loopback_url.clone().unwrap();
    register_direct(&h, &env.url, "dev").await;

    let spec = format!("{echo}:{local_port}");
    let mut pf = ForwardProc::spawn(&h, &["--json", "sb", "port-forward", "dev", &spec]).await;
    assert_eq!(echo_through(&pf.local_addr, b'1').await, vec![b'1'; 1024]);

    first.shutdown();
    first.wait().await;
    pf.wait_stderr("Lost connection to the cua daemon", Duration::from_secs(10))
        .await;

    let second = start_loopback_server(&h, "tok-second").await;
    assert_ne!(second.loopback_url.as_deref(), Some(first_url.as_str()));
    pf.wait_stderr("Reconnected to the cua daemon", Duration::from_secs(15))
        .await;
    assert_eq!(echo_through(&pf.local_addr, b'2').await, vec![b'2'; 1024]);

    // Also verify Ctrl-C/SIGINT exits cleanly while disconnected.
    second.shutdown();
    second.wait().await;
    pf.wait_stderr_count(
        "Lost connection to the cua daemon",
        2,
        Duration::from_secs(10),
    )
    .await;
    #[cfg(unix)]
    {
        send_signal(pf.child.id().unwrap(), libc::SIGINT);
        let status = pf.wait_exit(Duration::from_secs(10)).await;
        assert!(status.success(), "{status:?}\n{}", pf.stderr_log);
        let _rebound = TcpListener::bind(&pf.local_addr).await.unwrap();
    }
    #[cfg(not(unix))]
    {
        let _ = pf.child.kill().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn embedded_port_forward_survives_daemon_stop() {
    let env = fixtures::start_env(Some("t"), None).await;
    env.mock
        .state
        .advertise(&[cua_spacesd_client::tunnel::TUNNEL_FORWARD_FEATURE]);
    let echo = echo_server().await;
    let local_port = free_port();

    let mut h = Home::new();
    h.set("CUA_DAEMON_NO_RELAY", "1");
    h.run(&["daemon", "start", "--loopback", LOOPBACK])
        .await
        .ok();
    register_direct(&h, &env.url, "dev").await;

    let spec = format!("{echo}:{local_port}");
    let mut pf = ForwardProc::spawn(
        &h,
        &["--embedded", "--json", "sb", "port-forward", "dev", &spec],
    )
    .await;
    assert_eq!(echo_through(&pf.local_addr, b'e').await, vec![b'e'; 1024]);

    h.run(&["daemon", "stop"]).await.ok();
    tokio::time::sleep(Duration::from_millis(300)).await;
    pf.drain_stderr();
    assert!(
        !pf.stderr_log.contains("Lost connection"),
        "embedded forward should ignore daemon stop; stderr:\n{}",
        pf.stderr_log
    );
    assert_eq!(echo_through(&pf.local_addr, b'f').await, vec![b'f'; 1024]);

    let _ = pf.child.kill().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconnects_with_explicit_daemon_socket() {
    let env = fixtures::start_env(Some("t"), None).await;
    env.mock
        .state
        .advertise(&[cua_spacesd_client::tunnel::TUNNEL_FORWARD_FEATURE]);
    let echo = echo_server().await;
    let local_port = free_port();

    let mut h = Home::new();
    h.set("CUA_DAEMON_NO_RELAY", "1");
    let sock = h.dir.path().join("explicit.sock");
    let start_at = |h: &Home, sock: &std::path::Path| {
        let cua_home = h.cua_home();
        let sock = sock.to_path_buf();
        async move {
            let runtime = Runtime::new(RuntimeConfig {
                state_dir: Some(cua_home.join("sandboxes")),
                spaces_home: Some(cua_home),
                ..Default::default()
            })
            .unwrap();
            server::start(
                runtime,
                ServerConfig {
                    socket_path: Some(sock),
                    loopback: None,
                    token: "tok".into(),
                    discovery_path: None,
                    bridge_ticket_ttl: Duration::from_secs(30),
                },
            )
            .await
            .unwrap()
        }
    };

    let daemon_arg = format!("unix:{}", sock.display());
    let first = start_at(&h, &sock).await;
    h.run(&[
        "--daemon",
        &daemon_arg,
        "--json",
        "sb",
        "create",
        "--on",
        &format!("direct:{}", env.url),
        "--token",
        "t",
        "--name",
        "dev",
    ])
    .await
    .ok();

    let spec = format!("{echo}:{local_port}");
    let mut pf = ForwardProc::spawn(
        &h,
        &[
            "--daemon",
            &daemon_arg,
            "--json",
            "sb",
            "port-forward",
            "dev",
            &spec,
        ],
    )
    .await;
    assert_eq!(echo_through(&pf.local_addr, b'm').await, vec![b'm'; 1024]);

    first.shutdown();
    first.wait().await;
    pf.wait_stderr("Lost connection to the cua daemon", Duration::from_secs(10))
        .await;

    let second = start_at(&h, &sock).await;
    pf.wait_stderr("Reconnected to the cua daemon", Duration::from_secs(15))
        .await;
    assert_eq!(echo_through(&pf.local_addr, b'n').await, vec![b'n'; 1024]);

    let _ = pf.child.kill().await;
    second.shutdown();
    second.wait().await;
}
