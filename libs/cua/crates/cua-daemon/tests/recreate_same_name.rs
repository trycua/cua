//! A local Space deleted and created again under the same name must get a
//! fresh connection from the daemon runtime. The runtime caches a sandbox
//! handle and its cua-spacesd connection per `local:<name>`; the Spaces
//! delete paths (the `SpaceService` RPCs, the `delete_space` MCP tool, a
//! persistent agent's cleanup) go through `cua_spaces::Spaces::delete`, which
//! deletes by name in the sandbox manager and never saw those caches, so the
//! new Space (new port, new token) was reached through the old dead
//! connection until the daemon restarted ("Live video didn't start here").
//!
//! Fakes only: a loopback mock cua-spacesd per incarnation behind a local
//! runtime whose guest port 3211 maps to whichever mock is current.

use async_trait::async_trait;
use cua_daemon::{Error, Runtime as DaemonRuntime, RuntimeConfig};
use cua_sandbox_core::placement::On;
use cua_sandbox_core::{
    InstanceStatus, LocalEndpoints, LocalInstance, LocalRuntime, LocalStartSpec, LocalSummary,
    RuntimeError,
};
use cua_spaces::SpaceCreate;
use cua_spaces::mcp::McpServer;
use cua_spacesd_client::testing::{MockAuth, MockServer};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
    time::Duration,
};

const IMAGE: &str = "ghcr.io/trycua/linux:24.04";

/// A local runtime whose guest ports map to loopback listeners; the
/// listener a new instance gets is whatever `ports` holds when it starts.
#[derive(Default)]
struct PortRuntime {
    ports: Mutex<BTreeMap<u16, u16>>,
    running: Mutex<BTreeSet<String>>,
}

impl PortRuntime {
    fn point_at(&self, spacesd: &MockServer) {
        *self.ports.lock().unwrap() = [(3211, spacesd.addr.port())].into();
    }

    fn endpoints(&self) -> LocalEndpoints {
        LocalEndpoints {
            host: "127.0.0.1".into(),
            ports: self.ports.lock().unwrap().clone(),
            ..Default::default()
        }
    }
}

#[async_trait]
impl LocalRuntime for PortRuntime {
    fn backend(&self) -> String {
        "fake".into()
    }
    async fn start(&self, spec: &LocalStartSpec) -> Result<LocalInstance, RuntimeError> {
        self.running.lock().unwrap().insert(spec.name.clone());
        Ok(LocalInstance {
            name: spec.name.clone(),
            backend: "fake".into(),
            status: InstanceStatus::Running,
            endpoints: self.endpoints(),
        })
    }
    async fn stop(&self, name: &str) -> Result<(), RuntimeError> {
        self.running.lock().unwrap().remove(name);
        Ok(())
    }
    async fn resume(&self, name: &str) -> Result<LocalInstance, RuntimeError> {
        self.running.lock().unwrap().insert(name.into());
        Ok(LocalInstance {
            name: name.into(),
            backend: "fake".into(),
            status: InstanceStatus::Running,
            endpoints: self.endpoints(),
        })
    }
    async fn list(&self) -> Result<Vec<LocalSummary>, RuntimeError> {
        Ok(vec![])
    }
    async fn status(&self, name: &str) -> Result<InstanceStatus, RuntimeError> {
        match self.running.lock().unwrap().contains(name) {
            true => Ok(InstanceStatus::Running),
            false => Err(RuntimeError::NotFound(name.into())),
        }
    }
    async fn delete(&self, name: &str) -> Result<(), RuntimeError> {
        self.running.lock().unwrap().remove(name);
        Ok(())
    }
    async fn endpoints(&self, _: &str) -> Result<LocalEndpoints, RuntimeError> {
        Ok(self.endpoints())
    }
}

struct Fixture {
    daemon: DaemonRuntime,
    rt: Arc<PortRuntime>,
    // Keep the temp dirs alive.
    _dir: tempfile::TempDir,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let rt = Arc::new(PortRuntime::default());
    let daemon = DaemonRuntime::new(RuntimeConfig {
        state_dir: Some(dir.path().join("sandboxes")),
        spaces_home: Some(dir.path().to_path_buf()),
        local: Some(rt.clone()),
        env_probe_timeout: Some(Duration::from_secs(5)),
        ..Default::default()
    })
    .unwrap();
    Fixture {
        daemon,
        rt,
        _dir: dir,
    }
}

/// Creates local Space `name` the way the daemon does (`Spaces::create`).
async fn create(d: &DaemonRuntime, name: &str) {
    d.spaces()
        .create(SpaceCreate {
            on: Some(On::Local),
            image: Some(IMAGE.into()),
            spacesd: Some(true),
            name: Some(name.into()),
            timeout: Some(Duration::from_secs(30)),
            ..Default::default()
        })
        .await
        .unwrap()
        .ready()
        .unwrap();
}

/// The port of the cua-spacesd connection the daemon hands out for
/// `local:<name>` (what an `OpenMediaBridge` or an env passthrough uses).
async fn env_port(d: &DaemonRuntime, name: &str) -> Result<u16, Error> {
    // `OpenMediaBridge` asks for the sandbox's record first.
    let id = format!("local:{name}");
    let _ = d.record(&id).await;
    Ok(d.env(&id, None).await?.client.endpoint().port())
}

#[tokio::test]
async fn a_space_deleted_and_created_again_gets_a_fresh_connection() {
    let f = fixture();
    let (first, second) = (
        MockServer::start(MockAuth::default()).await,
        MockServer::start(MockAuth::default()).await,
    );
    assert_ne!(first.addr.port(), second.addr.port());

    f.rt.point_at(&first);
    create(&f.daemon, "same").await;
    assert_eq!(
        env_port(&f.daemon, "same").await.unwrap(),
        first.addr.port()
    );

    // The Spaces delete path, as `cua spaces delete` and the app use it.
    f.daemon.spaces().delete("local:same").await.unwrap();
    f.rt.point_at(&second);
    create(&f.daemon, "same").await;
    assert_eq!(
        env_port(&f.daemon, "same").await.unwrap(),
        second.addr.port(),
        "the new Space is reached through its own cua-spacesd, not the deleted one's"
    );
}

#[tokio::test]
async fn the_delete_space_tool_drops_the_connection_too() {
    let f = fixture();
    let (first, second) = (
        MockServer::start(MockAuth::default()).await,
        MockServer::start(MockAuth::default()).await,
    );

    f.rt.point_at(&first);
    create(&f.daemon, "tool").await;
    assert_eq!(
        env_port(&f.daemon, "tool").await.unwrap(),
        first.addr.port()
    );

    // `cua mcp` / the agents' `delete_space` run `Spaces::delete` in the
    // daemon without touching the SpaceService.
    let out = McpServer::new(f.daemon.spaces().clone())
        .call("delete_space", serde_json::json!({"space": "local:tool"}))
        .await;
    assert!(!out.is_error, "{out:?}");

    f.rt.point_at(&second);
    create(&f.daemon, "tool").await;
    assert_eq!(
        env_port(&f.daemon, "tool").await.unwrap(),
        second.addr.port()
    );
}

#[tokio::test]
async fn a_sandbox_deleted_behind_the_daemon_is_not_reused() {
    let f = fixture();
    let (first, second) = (
        MockServer::start(MockAuth::default()).await,
        MockServer::start(MockAuth::default()).await,
    );

    f.rt.point_at(&first);
    create(&f.daemon, "away").await;
    assert_eq!(
        env_port(&f.daemon, "away").await.unwrap(),
        first.addr.port()
    );

    // Another process (the CLI without a daemon, a second runtime) deletes
    // the sandbox: this runtime's caches get no call at all.
    let other = cua_sandbox_core::Sandboxes::builder()
        .local(f.rt.clone())
        .state_dir(f.daemon.sandboxes().state().dir())
        .build();
    other.delete("away").await.unwrap();
    f.daemon.spaces().remove("local:away").await.unwrap();
    assert!(
        env_port(&f.daemon, "away").await.is_err(),
        "a deleted sandbox is not reachable through its old connection"
    );
    assert!(
        f.daemon
            .list(None)
            .await
            .unwrap()
            .iter()
            .all(|r| r.name != "away"),
        "and is not listed as running"
    );

    f.rt.point_at(&second);
    create(&f.daemon, "away").await;
    assert_eq!(
        env_port(&f.daemon, "away").await.unwrap(),
        second.addr.port()
    );
}

#[tokio::test]
async fn a_connection_is_kept_while_the_sandbox_stays_the_same() {
    let f = fixture();
    let only = MockServer::start(MockAuth::default()).await;
    f.rt.point_at(&only);
    create(&f.daemon, "kept").await;
    for _ in 0..3 {
        assert_eq!(env_port(&f.daemon, "kept").await.unwrap(), only.addr.port());
    }
    // A power change rewrites the state file's status, not the sandbox.
    f.daemon
        .sandboxes()
        .state()
        .set_status("kept", "running")
        .unwrap();
    assert_eq!(env_port(&f.daemon, "kept").await.unwrap(), only.addr.port());
    assert!(
        f.daemon
            .list(None)
            .await
            .unwrap()
            .iter()
            .any(|r| r.name == "kept")
    );
}

#[tokio::test]
async fn another_sandboxes_state_file_does_not_drop_a_live_connection() {
    let f = fixture();
    let only = MockServer::start(MockAuth::default()).await;
    f.rt.point_at(&only);
    create(&f.daemon, "shared").await;
    assert_eq!(
        env_port(&f.daemon, "shared").await.unwrap(),
        only.addr.port()
    );
    // A local sandbox and a remembered direct connection of one name share
    // one state file: the direct one's overwrites the local one's, but the
    // local sandbox is still running and still the same.
    f.daemon
        .sandboxes()
        .remember_direct("shared", "http://127.0.0.1:9")
        .unwrap();
    assert_eq!(
        env_port(&f.daemon, "shared").await.unwrap(),
        only.addr.port()
    );
}

#[tokio::test]
async fn a_create_over_an_existing_name_keeps_the_recorded_token() {
    // A second create of a name that already has a sandbox must not mint a
    // new token: the running guest keeps the one it was started with, so a
    // new one in the record locks the Space out of itself (F56).
    let f = fixture();
    let only = MockServer::start(MockAuth::default()).await;
    f.rt.point_at(&only);
    create(&f.daemon, "again").await;
    let first = f
        .daemon
        .sandboxes()
        .recorded_env_token("again")
        .expect("the first create records a token");
    // The result does not matter (the sandbox exists); the record does.
    let _ = f
        .daemon
        .spaces()
        .create(SpaceCreate {
            on: Some(On::Local),
            image: Some(IMAGE.into()),
            spacesd: Some(true),
            name: Some("again".into()),
            timeout: Some(Duration::from_secs(30)),
            ..Default::default()
        })
        .await;
    assert_eq!(
        f.daemon.sandboxes().recorded_env_token("again").as_deref(),
        Some(first.as_str()),
        "a create over an existing name keeps its token"
    );
}

/// Answers every connection with `word`: a guest port of one Space.
async fn says(word: &'static [u8]) -> u16 {
    use tokio::io::AsyncWriteExt as _;
    let port = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let at = port.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut c, _)) = port.accept().await {
            let _ = c.write_all(word).await;
        }
    });
    at
}

/// What a connection to `addr` reads until it ends (nothing when refused).
async fn heard(addr: &str) -> Vec<u8> {
    use tokio::io::AsyncReadExt as _;
    let mut got = vec![];
    if let Ok(mut c) = tokio::net::TcpStream::connect(addr).await {
        let read = c.read_to_end(&mut got);
        let _ = tokio::time::timeout(Duration::from_secs(10), read).await;
    }
    got
}

/// Creates a Space that publishes guest port 8080 on host port `port`.
async fn create_with_port(f: &Fixture, name: &str, spacesd: &MockServer, port: u16) {
    *f.rt.ports.lock().unwrap() = [(3211, spacesd.addr.port()), (8080, port)].into();
    create(&f.daemon, name).await;
}

/// The host port of a Space that is gone goes to whatever asks for one next:
/// a forward made for the first Space must not lead there, whoever deleted it.
#[tokio::test]
async fn a_port_forward_ends_with_its_space() {
    let f = fixture();
    let spacesd = MockServer::start(MockAuth::default()).await;
    let port = says(b"port 8080").await;
    let forward = async |name: &str| {
        create_with_port(&f, name, &spacesd, port).await;
        let fwd = f.daemon.forward(&format!("local:{name}"), 8080).await;
        let addr = fwd.unwrap().local_addr.unwrap();
        assert_eq!(heard(&addr).await, b"port 8080", "{name}");
        addr
    };

    // Through the Spaces API, which this runtime is not told about.
    let addr = forward("spaces").await;
    f.daemon.spaces().delete("local:spaces").await.unwrap();
    assert_eq!(heard(&addr).await, b"", "deleted by the Spaces API");

    // By another process.
    let addr = forward("away").await;
    let other = cua_sandbox_core::Sandboxes::builder()
        .local(f.rt.clone())
        .state_dir(f.daemon.sandboxes().state().dir())
        .build();
    other.delete("away").await.unwrap();
    assert_eq!(heard(&addr).await, b"", "deleted by another process");

    // By the daemon's delete calls, which detach it: nothing listens.
    let addr = forward("rpc").await;
    f.daemon.spaces().delete("local:rpc").await.unwrap();
    f.daemon.detach("local:rpc").await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(tokio::net::TcpStream::connect(&addr).await.is_err());
}

/// A Space deleted and created again while a connection to the first one is
/// still being made: that connection is not kept for the second.
#[tokio::test]
async fn a_connection_made_too_late_is_not_kept_for_the_next_space() {
    use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
    let f = fixture();
    let (first, second) = (
        MockServer::start(MockAuth::default()).await,
        MockServer::start(MockAuth::default()).await,
    );
    // The first Space's port holds connections back while `held`.
    let (held, waiting) = (
        Arc::new(tokio::sync::watch::channel(false).0),
        Arc::new(AtomicBool::new(false)),
    );
    let slow = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let slow_port = slow.local_addr().unwrap().port();
    let (gate, seen, to) = (held.clone(), waiting.clone(), first.addr);
    tokio::spawn(async move {
        while let Ok((mut c, _)) = slow.accept().await {
            let (mut gate, seen) = (gate.subscribe(), seen.clone());
            tokio::spawn(async move {
                if *gate.borrow() {
                    seen.store(true, SeqCst);
                }
                let _ = gate.wait_for(|h| !h).await;
                let mut s = tokio::net::TcpStream::connect(to).await.unwrap();
                let _ = tokio::io::copy_bidirectional(&mut c, &mut s).await;
            });
        }
    });

    *f.rt.ports.lock().unwrap() = [(3211, slow_port)].into();
    create(&f.daemon, "race").await;
    held.send_replace(true);
    let d = f.daemon.clone();
    let late = tokio::spawn(async move { env_port(&d, "race").await });
    for _ in 0..200 {
        if waiting.load(SeqCst) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(waiting.load(SeqCst), "the first connection is being made");

    f.daemon.spaces().delete("local:race").await.unwrap();
    f.rt.point_at(&second);
    create(&f.daemon, "race").await;
    let _ = f.daemon.record("local:race").await;
    held.send_replace(false);
    let _ = late.await.unwrap();
    assert_eq!(
        env_port(&f.daemon, "race").await.unwrap(),
        second.addr.port(),
        "the new Space is not reached through the old one's connection"
    );
}
