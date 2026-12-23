//! A daemon that loses ownership of its home directory inode, `daemon.json`,
//! `cua.sock`, or `daemon.lock` stops cleanly instead of running orphaned loops,
//! and leaves its replacement's socket and discovery file untouched on exit.
#![cfg(unix)]

use cua_daemon::{
    Discovery, Runtime, RuntimeConfig,
    server::{self, Ownership, ServerConfig},
};
use std::time::Duration;

#[tokio::test]
async fn home_watchdog_fires_when_home_is_replaced_with_a_new_directory() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let (tx, rx) = tokio::sync::watch::channel(false);
    let task = tokio::spawn(server::home_watchdog(
        home.clone(),
        Duration::from_millis(10),
        tx.clone(),
        rx,
    ));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!*tx.borrow());
    // Rename away and recreate with a new inode between checks.
    std::fs::rename(&home, dir.path().join("home.old")).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
    assert!(*tx.borrow());
}

#[tokio::test]
async fn ownership_watchdog_fires_on_discovery_socket_or_lock_takeover() {
    let dir = tempfile::tempdir().unwrap();
    let disc = dir.path().join("daemon.json");
    let sock = dir.path().join("cua.sock");
    let lock = dir.path().join("daemon.lock");
    let write_disc = |pid: u32, token: &str| {
        Discovery {
            pid,
            socket_path: Some(sock.display().to_string()),
            loopback_url: None,
            token: Some(token.into()),
            version: "0".into(),
        }
        .write(&disc)
        .unwrap();
    };
    write_disc(100, "a");
    std::fs::write(&sock, b"").unwrap();
    std::fs::write(&lock, b"100").unwrap();
    let base = Ownership {
        discovery_path: Some(disc.clone()),
        socket: Some((sock.clone(), cua_daemon::file_id(&sock).unwrap())),
        lock: Some((lock.clone(), cua_daemon::target_file_id(&lock).unwrap())),
        pid: 100,
    };

    // 1. Discovery overwritten by another pid.
    let (tx, rx) = tokio::sync::watch::channel(false);
    let task = tokio::spawn(server::ownership_watchdog(
        base.clone(),
        Duration::from_millis(10),
        tx.clone(),
        rx,
    ));
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert!(!*tx.borrow());
    write_disc(200, "b");
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
    assert!(*tx.borrow());

    // 2. Socket inode replaced. Hold an open handle to the old file (matching a
    // live daemon's listener fd) so Linux filesystems do not immediately recycle
    // the unlinked inode number for the replacement file.
    write_disc(100, "a");
    let _old_sock = std::fs::File::open(&sock).unwrap();
    let (tx, rx) = tokio::sync::watch::channel(false);
    let task = tokio::spawn(server::ownership_watchdog(
        base.clone(),
        Duration::from_millis(10),
        tx.clone(),
        rx,
    ));
    std::fs::remove_file(&sock).unwrap();
    std::fs::write(&sock, b"new").unwrap();
    assert_ne!(
        cua_daemon::file_id(&sock).unwrap(),
        base.socket.as_ref().unwrap().1
    );
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
    assert!(*tx.borrow());

    // 3. Lock inode removed/replaced. Hold the old lock fd open just as
    // InstanceLock does so the new lock file gets a distinct inode on Linux.
    let mut lock_case = base;
    lock_case.socket = Some((sock.clone(), cua_daemon::file_id(&sock).unwrap()));
    let _old_lock = std::fs::File::open(&lock).unwrap();
    let (tx, rx) = tokio::sync::watch::channel(false);
    let task = tokio::spawn(server::ownership_watchdog(
        lock_case.clone(),
        Duration::from_millis(10),
        tx.clone(),
        rx,
    ));
    std::fs::remove_file(&lock).unwrap();
    std::fs::write(&lock, b"200").unwrap();
    assert_ne!(
        cua_daemon::target_file_id(&lock).unwrap(),
        lock_case.lock.as_ref().unwrap().1
    );
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
    assert!(*tx.borrow());
}

static CUA_HOME_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_superseded_daemon_stops_without_removing_its_replacements_files() {
    let _env_guard = CUA_HOME_LOCK.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    // SAFETY: serialized with `CUA_HOME_LOCK` to an isolated temp directory.
    unsafe { std::env::set_var("CUA_HOME", &home) };
    let sock = home.join("cua.sock");
    let disc = home.join("daemon.json");
    let rt = Runtime::new(RuntimeConfig {
        state_dir: Some(home.join("sandboxes")),
        spaces_home: Some(home.join("spaces")),
        ..Default::default()
    })
    .unwrap();
    let h = server::start(
        rt,
        ServerConfig {
            socket_path: Some(sock.clone()),
            loopback: None,
            token: "old-token".into(),
            discovery_path: Some(disc.clone()),
            bridge_ticket_ttl: Duration::from_secs(30),
        },
    )
    .await
    .unwrap();

    // Simulate a replacement daemon replacing both the socket and discovery.
    std::fs::remove_file(&sock).unwrap();
    let _replacement = std::os::unix::net::UnixListener::bind(&sock).unwrap();
    let new_sock_id = cua_daemon::file_id(&sock).unwrap();
    let replacement_disc = Discovery {
        pid: std::process::id().wrapping_add(1).max(2),
        socket_path: Some(sock.display().to_string()),
        loopback_url: None,
        token: Some("new-token".into()),
        version: "99".into(),
    };
    replacement_disc.write(&disc).unwrap();

    tokio::time::timeout(Duration::from_secs(30), h.wait())
        .await
        .expect("superseded daemon shuts down automatically");
    assert_eq!(
        cua_daemon::file_id(&sock),
        Some(new_sock_id),
        "replacement socket must remain intact"
    );
    assert_eq!(
        Discovery::read(&disc),
        Some(replacement_disc),
        "replacement discovery must remain intact"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_and_confirm_exit_verifies_info_pid_and_uses_given_discovery() {
    use cua_daemon::client::{DaemonAddress, DaemonClient, stop_and_confirm_exit};
    let _env_guard = CUA_HOME_LOCK.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let home_default = dir.path().join("default");
    let home_other = dir.path().join("other");
    std::fs::create_dir_all(&home_default).unwrap();
    std::fs::create_dir_all(&home_other).unwrap();
    // SAFETY: serialized with `CUA_HOME_LOCK` to an isolated temp directory.
    unsafe { std::env::set_var("CUA_HOME", &home_default) };

    let sock_default = home_default.join("cua.sock");
    let disc_default = home_default.join("daemon.json");
    let rt_default = Runtime::new(RuntimeConfig {
        state_dir: Some(home_default.join("sandboxes")),
        spaces_home: Some(home_default.join("spaces")),
        ..Default::default()
    })
    .unwrap();
    let h_default = server::start(
        rt_default,
        ServerConfig {
            socket_path: Some(sock_default.clone()),
            loopback: None,
            token: "tok-default".into(),
            discovery_path: Some(disc_default.clone()),
            bridge_ticket_ttl: Duration::from_secs(30),
        },
    )
    .await
    .unwrap();

    // Start a second daemon under `home_other` whose `info.pid` is `std::process::id()`.
    let sock_other = home_other.join("cua.sock");
    let disc_other = home_other.join("daemon.json");
    let rt_other = Runtime::new(RuntimeConfig {
        state_dir: Some(home_other.join("sandboxes")),
        spaces_home: Some(home_other.join("spaces")),
        ..Default::default()
    })
    .unwrap();
    let h_other = server::start(
        rt_other,
        ServerConfig {
            socket_path: Some(sock_other.clone()),
            loopback: None,
            token: "tok-other".into(),
            discovery_path: None,
            bridge_ticket_ttl: Duration::from_secs(30),
        },
    )
    .await
    .unwrap();

    let mut dead = std::process::Command::new("true").spawn().unwrap();
    let dead_pid = dead.id();
    dead.wait().unwrap();

    // 1. `disc_other` claims `dead_pid` but points to `h_other` (pid == self):
    //    `stop_and_confirm_exit` must NOT call `shutdown()` because `info.pid != dead_pid`.
    Discovery {
        pid: dead_pid,
        socket_path: Some(sock_other.display().to_string()),
        loopback_url: None,
        token: Some("tok-other".into()),
        version: "0".into(),
    }
    .write(&disc_other)
    .unwrap();
    let res = stop_and_confirm_exit(&disc_other, dead_pid, Duration::from_millis(200)).await;
    assert!(
        res.is_err(),
        "discovery still lists dead_pid with a live listener"
    );
    let client_other = DaemonClient::new(DaemonAddress::Socket(sock_other.clone())).unwrap();
    assert_eq!(
        client_other.info().await.expect("h_other stayed up").pid,
        std::process::id()
    );
    let client_default = DaemonClient::new(DaemonAddress::Socket(sock_default.clone())).unwrap();
    assert!(
        client_default.info().await.is_ok(),
        "default daemon untouched"
    );

    // 2. Removing `disc_other` lets `stop_and_confirm_exit(&disc_other, dead_pid, ...)`
    //    succeed immediately even while `h_default` is live at `default_discovery_path()`.
    std::fs::remove_file(&disc_other).unwrap();
    assert!(
        !stop_and_confirm_exit(&disc_other, dead_pid, Duration::from_secs(5))
            .await
            .unwrap()
    );

    // 3. When `disc_other` matches `info.pid` (self), `shutdown()` IS sent to
    //    `h_other` (never to `h_default`), and `terminate_daemon` refuses self.
    Discovery {
        pid: std::process::id(),
        socket_path: Some(sock_other.display().to_string()),
        loopback_url: None,
        token: Some("tok-other".into()),
        version: "0".into(),
    }
    .write(&disc_other)
    .unwrap();
    let _ =
        stop_and_confirm_exit(&disc_other, std::process::id(), Duration::from_millis(200)).await;
    tokio::time::timeout(Duration::from_secs(5), h_other.wait())
        .await
        .expect("h_other received Shutdown via disc_other");
    assert!(
        client_default.info().await.is_ok(),
        "default daemon must still be running"
    );

    // Clean up `h_default`.
    let _ = client_default.shutdown().await;
    let _ = tokio::time::timeout(Duration::from_secs(5), h_default.wait()).await;
}
