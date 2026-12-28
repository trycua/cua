//! Handles through `cua daemon` keep working when their Space is stopped and
//! started: the daemon's token for the env of a Space ends with that run, and
//! the SDK asks for the next one. Fakes, temp dirs and loopback only.

use async_trait::async_trait;
use cua_daemon::{
    CreateRequest, Runtime, RuntimeConfig,
    server::{self, DaemonHandle, ServerConfig},
};
use cua_sandbox_core::{
    InstanceStatus, LocalEndpoints, LocalInstance, LocalRuntime, LocalStartSpec, LocalSummary,
    PowerControl, ProviderKind, RuntimeError,
};
use cua_sdk::{Cua, CuaError, Space, SpacesdClient};
use cua_spacesd_client::testing::{MockAuth, MockServer};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};

/// Local sandboxes whose cua-spacesd is one mock.
struct FakeRuntime {
    spacesd: MockServer,
    running: Mutex<BTreeMap<String, bool>>,
}

impl FakeRuntime {
    fn endpoints(&self) -> LocalEndpoints {
        LocalEndpoints {
            host: "127.0.0.1".into(),
            ports: [(3211, self.spacesd.addr.port())].into(),
            ..Default::default()
        }
    }

    fn on(&self, name: &str) -> LocalInstance {
        self.running.lock().unwrap().insert(name.into(), true);
        LocalInstance {
            name: name.into(),
            backend: "gvisor".into(),
            status: InstanceStatus::Running,
            endpoints: self.endpoints(),
        }
    }

    /// Commands that ran in the Space.
    fn commands(&self) -> usize {
        self.spacesd.state.started_processes().len()
    }
}

#[async_trait]
impl LocalRuntime for FakeRuntime {
    fn backend(&self) -> String {
        "gvisor".into()
    }
    fn power_control(&self, _: &str) -> Option<PowerControl> {
        Some(PowerControl::Stop)
    }
    async fn start(&self, spec: &LocalStartSpec) -> Result<LocalInstance, RuntimeError> {
        Ok(self.on(&spec.name))
    }
    async fn stop(&self, name: &str) -> Result<(), RuntimeError> {
        self.running.lock().unwrap().insert(name.into(), false);
        Ok(())
    }
    async fn suspend(&self, name: &str) -> Result<(), RuntimeError> {
        self.stop(name).await
    }
    async fn resume(&self, name: &str) -> Result<LocalInstance, RuntimeError> {
        Ok(self.on(name))
    }
    async fn list(&self) -> Result<Vec<LocalSummary>, RuntimeError> {
        Ok(vec![])
    }
    async fn status(&self, name: &str) -> Result<InstanceStatus, RuntimeError> {
        match self.running.lock().unwrap().get(name) {
            Some(true) => Ok(InstanceStatus::Running),
            Some(false) => Ok(InstanceStatus::Stopped),
            None => Err(RuntimeError::NotFound(name.into())),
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
    runtime: Runtime,
    fake: Arc<FakeRuntime>,
    cua: Arc<Cua>,
    _daemon: DaemonHandle,
    _dir: tempfile::TempDir,
}

/// A daemon with one running Space, `local:box`.
async fn fixture() -> Fixture {
    let fake = Arc::new(FakeRuntime {
        spacesd: MockServer::start(MockAuth::default()).await,
        running: Default::default(),
    });
    let dir = tempfile::tempdir().unwrap();
    let runtime = Runtime::new(RuntimeConfig {
        state_dir: Some(dir.path().join("sandboxes")),
        spaces_home: Some(dir.path().join("cua")),
        local: Some(fake.clone()),
        env_probe_timeout: Some(Duration::from_secs(5)),
        ..Default::default()
    })
    .unwrap();
    let daemon = server::start(
        runtime.clone(),
        ServerConfig {
            socket_path: None,
            loopback: Some(([127, 0, 0, 1], 0).into()),
            token: "daemon-token".into(),
            discovery_path: None,
            bridge_ticket_ttl: Duration::from_secs(60),
        },
    )
    .await
    .unwrap();
    runtime
        .create(CreateRequest {
            provider: Some(ProviderKind::Local),
            image: "cua-test/linux:latest".into(),
            name: Some("box".into()),
            spacesd: Some(false),
            ..Default::default()
        })
        .await
        .unwrap();
    let url = daemon.loopback_url.clone();
    Fixture {
        runtime,
        fake,
        cua: Cua::connect(url, Some("daemon-token".into())).unwrap(),
        _daemon: daemon,
        _dir: dir,
    }
}

impl Fixture {
    async fn restart(&self) {
        self.runtime.spaces().stop("local:box").await.unwrap();
        self.runtime.spaces().start("local:box").await.unwrap();
    }
}

async fn echo(space: &Space) -> Result<String, CuaError> {
    Ok(space.bash("echo hi".into(), None).await?.stdout)
}

async fn echo_through(env: &SpacesdClient) -> Result<(), CuaError> {
    env.sh("echo hi".into(), None).await.map(drop)
}

async fn bearer(space: &Space) -> String {
    let headers = space.websocket_headers().await.unwrap();
    assert_eq!(headers.len(), 1);
    assert_eq!(headers[0].name, "authorization");
    headers[0].value.clone()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_space_handle_works_after_a_stop_and_a_start() {
    let f = fixture().await;
    let space = f.cua.spaces().space("local:box".into()).await.unwrap();
    assert_eq!(echo(&space).await.unwrap(), "hi\n");
    let first = bearer(&space).await;
    assert!(first.starts_with("Bearer cua_svc_"));

    for _ in 0..2 {
        let old = bearer(&space).await;
        f.restart().await;
        // The first call works, and its command runs once.
        let before = f.fake.commands();
        assert_eq!(echo(&space).await.unwrap(), "hi\n");
        assert_eq!(f.fake.commands() - before, 1);
        // So do sockets opened from now on.
        assert_ne!(bearer(&space).await, old);
        assert_eq!(echo(&space).await.unwrap(), "hi\n");
    }

    // Calls refused at the same time share the new token.
    f.restart().await;
    let calls = (0..8).map(|_| {
        let space = space.clone();
        tokio::spawn(async move {
            // At most the call that was refused fails.
            match echo(&space).await {
                Err(CuaError::Unauthenticated(_)) => echo(&space).await,
                r => r,
            }
        })
    });
    for call in calls.collect::<Vec<_>>() {
        assert_eq!(call.await.unwrap().unwrap(), "hi\n");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_taken_from_a_handle_gets_the_new_token() {
    let f = fixture().await;
    let space = f.cua.spaces().space("local:box".into()).await.unwrap();
    let sandbox = f.cua.sandboxes().connect("local:box".into()).await.unwrap();
    for of_sandbox in [false, true] {
        let env = &match of_sandbox {
            true => sandbox.spacesd(None).await.unwrap(),
            false => space.spacesd().unwrap(),
        };
        echo_through(env).await.unwrap();
        let old = env.current_ws_headers().await.unwrap();
        f.restart().await;
        // Only the call that found the token ended fails.
        assert!(matches!(
            echo_through(env).await,
            Err(CuaError::Unauthenticated(_))
        ));
        echo_through(env).await.unwrap();
        assert_ne!(env.current_ws_headers().await.unwrap(), old);
    }
    // The handle shares what its client learned.
    assert_eq!(echo(&space).await.unwrap(), "hi\n");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deleted_space_stays_refused() {
    let f = fixture().await;
    let space = f.cua.spaces().space("local:box".into()).await.unwrap();
    echo(&space).await.unwrap();
    f.runtime.delete("local:box").await.unwrap();
    let before = f.fake.commands();
    assert!(echo(&space).await.is_err());
    assert_eq!(f.fake.commands(), before, "nothing reached the Space");
}
