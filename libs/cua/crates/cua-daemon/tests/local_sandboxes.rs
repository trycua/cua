//! A persisted local sandbox created via `Runtime::create` (without an entry
//! in `spaces.json`) is returned by `SpaceService.ListSpaces` (both default and
//! `known_now`), resolved by `ResolveSpace`, and connectable via `ConnectSpace`,
//! matching `SandboxService.ListSandboxes`.

use async_trait::async_trait;
use cua_daemon::{
    CreateRequest, Runtime as DaemonRuntime, RuntimeConfig,
    client::{DaemonAddress, DaemonClient},
    server::{self, ServerConfig},
};
use cua_proto::daemon::v1 as pb;
use cua_sandbox_core::{
    InstanceStatus, LocalEndpoints, LocalInstance, LocalRuntime, LocalStartSpec, LocalSummary,
    ProviderKind, RuntimeError,
};
use cua_spacesd_client::testing::{MockAuth, MockServer};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const IMAGE: &str = "cua-test/linux:latest";
const TOKEN: &str = "daemon-local-demo-tok";

struct FakeRuntime {
    port: u16,
    running: Mutex<BTreeMap<String, bool>>,
}

#[async_trait]
impl LocalRuntime for FakeRuntime {
    fn backend(&self) -> String {
        "gvisor".into()
    }
    async fn start(&self, spec: &LocalStartSpec) -> Result<LocalInstance, RuntimeError> {
        self.running.lock().unwrap().insert(spec.name.clone(), true);
        Ok(LocalInstance {
            name: spec.name.clone(),
            backend: "gvisor".into(),
            status: InstanceStatus::Running,
            endpoints: LocalEndpoints {
                host: "127.0.0.1".into(),
                ports: [(3211, self.port)].into(),
                ..Default::default()
            },
        })
    }
    async fn stop(&self, name: &str) -> Result<(), RuntimeError> {
        self.running.lock().unwrap().insert(name.into(), false);
        Ok(())
    }
    async fn resume(&self, name: &str) -> Result<LocalInstance, RuntimeError> {
        self.running.lock().unwrap().insert(name.into(), true);
        Ok(LocalInstance {
            name: name.into(),
            backend: "gvisor".into(),
            status: InstanceStatus::Running,
            endpoints: LocalEndpoints {
                host: "127.0.0.1".into(),
                ports: [(3211, self.port)].into(),
                ..Default::default()
            },
        })
    }
    async fn list(&self) -> Result<Vec<LocalSummary>, RuntimeError> {
        Ok(self
            .running
            .lock()
            .unwrap()
            .iter()
            .map(|(name, on)| LocalSummary {
                name: name.clone(),
                backend: "gvisor".into(),
                status: if *on {
                    InstanceStatus::Running
                } else {
                    InstanceStatus::Stopped
                },
            })
            .collect())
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
    async fn endpoints(&self, _name: &str) -> Result<LocalEndpoints, RuntimeError> {
        Ok(LocalEndpoints {
            host: "127.0.0.1".into(),
            ports: [(3211, self.port)].into(),
            ..Default::default()
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn space_service_lists_resolves_and_connects_unregistered_local_sandboxes() {
    let srv = MockServer::start(MockAuth {
        token: Some(TOKEN.into()),
        ..Default::default()
    })
    .await;
    let dir = tempfile::tempdir().unwrap();
    let rt = Arc::new(FakeRuntime {
        port: srv.addr.port(),
        running: Mutex::new(BTreeMap::new()),
    });
    let runtime = DaemonRuntime::new(RuntimeConfig {
        state_dir: Some(dir.path().join("sandboxes")),
        spaces_home: Some(dir.path().join("cua")),
        local: Some(rt),
        env_probe_timeout: Some(Duration::from_secs(5)),
        ..Default::default()
    })
    .unwrap();

    runtime
        .create(CreateRequest {
            provider: Some(ProviderKind::Local),
            image: IMAGE.into(),
            name: Some("local-demo".into()),
            token: Some(TOKEN.into()),
            spacesd: Some(false),
            ..Default::default()
        })
        .await
        .unwrap();
    // Remembered direct sandboxes stay out of `ListSpaces`.
    runtime
        .sandboxes()
        .remember_direct("direct-only", &format!("http://{}", srv.addr))
        .unwrap();
    assert!(!dir.path().join("cua/spaces.json").exists());

    let handle = server::start(
        runtime.clone(),
        ServerConfig {
            socket_path: None,
            loopback: Some("127.0.0.1:0".parse().unwrap()),
            token: "daemon-tok".into(),
            discovery_path: None,
            bridge_ticket_ttl: Duration::from_secs(30),
        },
    )
    .await
    .unwrap();
    let client = DaemonClient::new(
        DaemonAddress::resolve(handle.loopback_url.as_deref(), Some("daemon-tok".into())).unwrap(),
    )
    .unwrap();
    let mut svc = client.spaces();

    for known_now in [false, true] {
        let listed = svc
            .list_spaces(pb::ListSpacesRequest { known_now })
            .await
            .unwrap()
            .into_inner()
            .spaces;
        assert_eq!(listed.len(), 1, "known_now={known_now}: {listed:?}");
        assert_eq!(listed[0].id, "local:local-demo");
        assert_eq!(listed[0].name, "local-demo");
        assert_eq!(listed[0].kind, "container");
        assert!(listed[0].added_at.is_some());
        assert!(listed[0].created_at_unix > 0);
        assert!(!listed[0].children);
    }

    let resolved = svc
        .resolve_space(pb::ResolveSpaceRequest {
            space: "local-demo".into(),
        })
        .await
        .unwrap()
        .into_inner()
        .space
        .unwrap();
    assert_eq!(resolved.id, "local:local-demo");
    assert!(!resolved.children);

    svc.set_space_children(pb::SetSpaceChildrenRequest {
        space: "local:local-demo".into(),
        enabled: true,
    })
    .await
    .unwrap();
    for known_now in [false, true] {
        let listed = svc
            .list_spaces(pb::ListSpacesRequest { known_now })
            .await
            .unwrap()
            .into_inner()
            .spaces;
        assert_eq!(listed.len(), 1, "known_now={known_now}: {listed:?}");
        assert!(listed[0].children, "known_now={known_now}");
    }
    let resolved_with_children = svc
        .resolve_space(pb::ResolveSpaceRequest {
            space: "local-demo".into(),
        })
        .await
        .unwrap()
        .into_inner()
        .space
        .unwrap();
    assert!(resolved_with_children.children);
    assert!(!dir.path().join("cua/spaces.json").exists());

    let connected = svc
        .connect_space(pb::ConnectSpaceRequest {
            space: "local:local-demo".into(),
        })
        .await
        .unwrap()
        .into_inner();
    assert!(!connected.env_url.is_empty());
    assert_eq!(connected.space.unwrap().id, "local:local-demo");
    assert!(!dir.path().join("cua/spaces.json").exists());

    runtime.delete("local-demo").await.unwrap();
    let after = svc
        .list_spaces(pb::ListSpacesRequest { known_now: true })
        .await
        .unwrap()
        .into_inner()
        .spaces;
    assert!(after.is_empty(), "{after:?}");

    // Recreating with the same name and a newer `created_at` must not inherit
    // the deleted sandbox's spawn capability.
    runtime
        .create(CreateRequest {
            provider: Some(ProviderKind::Local),
            image: IMAGE.into(),
            name: Some("local-demo".into()),
            token: Some(TOKEN.into()),
            spacesd: Some(false),
            ..Default::default()
        })
        .await
        .unwrap();
    let state_path = dir.path().join("sandboxes/local-demo.json");
    let mut state: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&state_path).unwrap()).unwrap();
    state["created_at"] = serde_json::Value::String("2099-01-01T00:00:00Z".into());
    std::fs::write(&state_path, state.to_string()).unwrap();
    let recreated = svc
        .list_spaces(pb::ListSpacesRequest { known_now: true })
        .await
        .unwrap()
        .into_inner()
        .spaces;
    assert_eq!(recreated.len(), 1);
    assert!(!recreated[0].children);
    let recreated_resolved = svc
        .resolve_space(pb::ResolveSpaceRequest {
            space: "local-demo".into(),
        })
        .await
        .unwrap()
        .into_inner()
        .space
        .unwrap();
    assert!(!recreated_resolved.children);

    handle.shutdown();
    handle.wait().await;
}
