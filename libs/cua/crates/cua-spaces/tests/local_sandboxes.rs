//! Persisted local sandboxes created through the sandbox API (`cua sandbox
//! create`, `cua sb fork`, SDK `sandboxes().create`) without an entry in
//! `spaces.json` are still listed, resolved, and connectable as `local:<name>`
//! Spaces without mutating the registry or firing extension attach hooks.

use async_trait::async_trait;
use cua_sandbox_core::placement::On;
use cua_sandbox_core::{
    CreateOptions, InstanceStatus, LocalEndpoints, LocalInstance, LocalRuntime, LocalStartSpec,
    LocalSummary, PowerControl, ProviderKind, Resize, RuntimeError, Sandboxes,
};
use cua_spaces::{Provider, SpaceCreate, Spaces};
use cua_spacesd_client::testing::{MockAuth, MockServer};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const IMAGE: &str = "cua-test/linux:latest";
const TOKEN: &str = "local-demo-token-4819";

#[derive(Default)]
struct FakeRuntime {
    ports: Mutex<BTreeMap<String, BTreeMap<u16, u16>>>,
    started: Mutex<Vec<String>>,
    running: Mutex<BTreeMap<String, bool>>,
    deleted: Mutex<Vec<String>>,
    resumed: Mutex<Vec<String>>,
}

#[async_trait]
impl LocalRuntime for FakeRuntime {
    fn backend(&self) -> String {
        "gvisor".into()
    }
    fn power_control(&self, _backend: &str) -> Option<PowerControl> {
        Some(PowerControl::Suspend)
    }
    async fn start(&self, spec: &LocalStartSpec) -> Result<LocalInstance, RuntimeError> {
        self.started.lock().unwrap().push(spec.name.clone());
        self.running.lock().unwrap().insert(spec.name.clone(), true);
        let ports = self
            .ports
            .lock()
            .unwrap()
            .get(&spec.name)
            .cloned()
            .unwrap_or_default();
        Ok(LocalInstance {
            name: spec.name.clone(),
            backend: "gvisor".into(),
            status: InstanceStatus::Running,
            endpoints: LocalEndpoints {
                host: "127.0.0.1".into(),
                ports,
                ..Default::default()
            },
        })
    }
    async fn stop(&self, name: &str) -> Result<(), RuntimeError> {
        self.running.lock().unwrap().insert(name.into(), false);
        Ok(())
    }
    async fn suspend(&self, name: &str) -> Result<(), RuntimeError> {
        self.stop(name).await
    }
    async fn resume(&self, name: &str) -> Result<LocalInstance, RuntimeError> {
        self.resumed.lock().unwrap().push(name.into());
        self.running.lock().unwrap().insert(name.into(), true);
        let ports = self
            .ports
            .lock()
            .unwrap()
            .get(name)
            .cloned()
            .unwrap_or_default();
        Ok(LocalInstance {
            name: name.into(),
            backend: "gvisor".into(),
            status: InstanceStatus::Running,
            endpoints: LocalEndpoints {
                host: "127.0.0.1".into(),
                ports,
                ..Default::default()
            },
        })
    }
    async fn resize(&self, name: &str, _shape: &Resize) -> Result<LocalInstance, RuntimeError> {
        self.resume(name).await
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
        self.deleted.lock().unwrap().push(name.into());
        self.running.lock().unwrap().remove(name);
        Ok(())
    }
    async fn endpoints(&self, name: &str) -> Result<LocalEndpoints, RuntimeError> {
        let ports = self
            .ports
            .lock()
            .unwrap()
            .get(name)
            .cloned()
            .unwrap_or_default();
        Ok(LocalEndpoints {
            host: "127.0.0.1".into(),
            ports,
            ..Default::default()
        })
    }
}

#[cfg(feature = "mcp")]
#[derive(Default)]
struct RecordingExtension {
    connected: Mutex<Vec<String>>,
    dropped: Mutex<Vec<String>>,
}

#[cfg(feature = "mcp")]
impl cua_spaces::extension::SpacesExtension for RecordingExtension {
    fn name(&self) -> &str {
        "recording"
    }
    fn serves(&self, _tool: &str) -> bool {
        false
    }
    fn call_tool<'a>(
        &'a self,
        _call: cua_spaces::extension::ToolCall<'a>,
    ) -> cua_spaces::extension::BoxFuture<'a, cua_spaces::Result<cua_spaces::mcp::ToolOutcome>>
    {
        Box::pin(async { Err(cua_spaces::Error::invalid("unsupported")) })
    }
    fn space_connected(&self, _spaces: &Spaces, space: &str) {
        self.connected.lock().unwrap().push(space.to_string());
    }
    fn space_dropped<'a>(
        &'a self,
        _spaces: &'a Spaces,
        space: &'a str,
    ) -> cua_spaces::extension::BoxFuture<'a, ()> {
        let space = space.to_string();
        Box::pin(async move {
            self.dropped.lock().unwrap().push(space);
        })
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

fn write_state(dir: &Path, name: &str, value: serde_json::Value) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join(format!("{name}.json")), value.to_string()).unwrap();
}

#[tokio::test]
async fn persisted_local_sandboxes_are_listed_resolved_and_connectable_without_registering() {
    let srv = MockServer::start(MockAuth {
        token: Some(TOKEN.into()),
        ..Default::default()
    })
    .await;
    let rt = Arc::new(FakeRuntime::default());
    rt.ports
        .lock()
        .unwrap()
        .insert("local-demo".into(), [(3211, srv.addr.port())].into());
    let home = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let sandboxes = Sandboxes::builder()
        .local(rt.clone())
        .state_dir(state.path())
        .build();
    #[cfg_attr(not(feature = "mcp"), allow(unused_mut))]
    let mut builder = Spaces::builder()
        .home(home.path())
        .sandboxes(sandboxes.clone());
    #[cfg(feature = "mcp")]
    let ext = Arc::new(RecordingExtension::default());
    #[cfg(feature = "mcp")]
    {
        builder = builder.extension(ext.clone());
    }
    let spaces = builder.build();

    // Create a local sandbox through the sandbox API only (no spaces.json).
    let mut opts = CreateOptions::new(ProviderKind::Local, IMAGE)
        .name("local-demo")
        .service("api", 8080);
    opts.env_token = Some(TOKEN.into());
    opts.spacesd = Some(false);
    sandboxes.create(opts).await.unwrap();

    // Plain sandbox without a published spacesd port.
    let mut plain = CreateOptions::new(ProviderKind::Local, IMAGE).name("plain-box");
    plain.spacesd = Some(false);
    sandboxes.create(plain).await.unwrap();

    // Stopped local sandbox keeps its power state from the state file.
    write_state(
        state.path(),
        "sleeping",
        serde_json::json!({
            "name": "sleeping",
            "runtime_type": "gvisor",
            "image": {"registry": IMAGE},
            "host": "127.0.0.1",
            "api_port": 3211,
            "os_type": "linux",
            "arch": "arm64",
            "status": "stopped",
            "created_at": "2026-10-07T10:31:14+00:00",
        }),
    );

    // Non-local state files (direct and contrib) must not be projected.
    write_state(
        state.path(),
        "direct-remembered",
        serde_json::json!({
            "name": "direct-remembered",
            "runtime_type": "direct",
            "image": {},
            "host": "127.0.0.1",
            "api_port": 9,
            "status": "running",
            "created_at": "2026-10-07T10:31:14+00:00",
        }),
    );
    write_state(
        state.path(),
        "aws-box",
        serde_json::json!({
            "name": "aws-box",
            "runtime_type": "aws",
            "image": {},
            "host": "",
            "api_port": 3211,
            "status": "running",
            "created_at": "2026-10-07T10:31:14+00:00",
            "contrib_provider": "aws",
            "contrib_id": "i-1234",
        }),
    );

    // In-progress/retained local create journals hide fresh entries, not borrowed ones.
    let creating = home.path().join("creating");
    std::fs::create_dir_all(&creating).unwrap();
    write_state(
        state.path(),
        "half-created",
        serde_json::json!({
            "name": "half-created",
            "runtime_type": "gvisor",
            "image": {},
            "host": "127.0.0.1",
            "api_port": 3211,
            "status": "running",
            "created_at": "2026-10-07T10:31:14+00:00",
        }),
    );
    std::fs::write(
        creating.join("half-created.json"),
        serde_json::json!({
            "name": "half-created",
            "pid": std::process::id(),
            "spacesd": true,
            "started": 0
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        creating.join("borrowed-demo.json"),
        serde_json::json!({
            "kind": "local",
            "id": "local:local-demo",
            "name": "local-demo",
            "pid": std::process::id(),
            "spacesd": true,
            "started": 0,
            "made": [{"type": "local_sandbox", "name": "local-demo", "fresh": false}]
        })
        .to_string(),
    )
    .unwrap();

    // Listed via list(), list_all(), and list_known(), without creating spaces.json.
    let listed = spaces.list().unwrap();
    let ids: Vec<&str> = listed.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(
        ids,
        ["local:local-demo", "local:plain-box", "local:sleeping"]
    );
    assert!(!home.path().join("spaces.json").exists());

    let demo = &listed[0];
    assert_eq!(demo.name, "local-demo");
    assert_eq!(demo.provider, Provider::Local);
    assert_eq!(demo.os, "linux");
    assert_eq!(demo.image, IMAGE);
    assert_eq!(demo.kind, "container");
    assert_eq!(demo.services, ["api"]);
    assert_eq!(demo.power, "suspend");
    assert_eq!(demo.power_state, "running");
    assert!(demo.added_at.is_some());
    assert!(demo.created_at_unix > 0);
    assert!(demo.features.is_empty());

    let sleeping = &listed[2];
    assert_eq!(sleeping.power, "suspend");
    assert_eq!(sleeping.power_state, "stopped");
    assert_eq!(sleeping.arch, "arm64");
    assert_eq!(sleeping.added_at.as_deref(), Some("2026-10-07T10:31:14Z"));

    assert_eq!(spaces.list_all().await.unwrap().len(), 3);
    assert_eq!(
        spaces
            .list_known(Duration::from_secs(1))
            .await
            .unwrap()
            .spaces
            .len(),
        3
    );

    // Resolves by bare name and canonical id; hidden/missing entries do not.
    assert_eq!(
        spaces.resolve("local-demo").unwrap().to_string(),
        "local:local-demo"
    );
    assert_eq!(
        spaces.find("local-demo").await.unwrap().id,
        "local:local-demo"
    );
    assert_eq!(
        spaces.find("local:local-demo").await.unwrap().name,
        "local-demo"
    );
    assert!(spaces.resolve("half-created").is_err());
    assert!(spaces.find("local:half-created").await.is_err());
    assert!(spaces.resolve("direct-remembered").is_err());
    assert!(spaces.resolve("aws-box").is_err());

    // Connecting works using the sandbox's recorded token without registering
    // or triggering extension attach events.
    let connected = spaces.space("local:local-demo").await.unwrap();
    assert!(connected.has_spacesd());
    let out = connected
        .bash("echo from-sandbox", Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(out.stdout, "from-sandbox\n");
    assert!(!home.path().join("spaces.json").exists());
    #[cfg(feature = "mcp")]
    assert!(ext.connected.lock().unwrap().is_empty());

    // A sandbox without spacesd connects as a generic Space.
    let plain_space = spaces.space("local:plain-box").await.unwrap();
    assert!(!plain_space.has_spacesd());

    // Missing and journal-claimed sandboxes still fail to connect.
    let missing_err = match spaces.space("local:no-such-box").await {
        Err(e) => e.to_string(),
        Ok(_) => panic!("expected missing local sandbox to fail"),
    };
    assert!(missing_err.contains("is not registered"), "{missing_err}");
    assert!(spaces.space("local:half-created").await.is_err());

    // Relay publish status/states ignore unregistered local sandboxes.
    #[cfg(feature = "spaces-agents")]
    {
        assert!(spaces.relay_states(&listed).is_empty());
        let st = spaces.relay_publish_status(&listed).await;
        assert_eq!(st.running, 0);
        assert_eq!(st.stopped, 0);
        assert!(st.not_listed.is_empty());
    }

    // Starting an unregistered local sandbox resumes it without writing
    // space-meta.json or firing extension attach hooks.
    rt.running.lock().unwrap().insert("sleeping".into(), false);
    spaces.start("local:sleeping").await.unwrap();
    assert_eq!(rt.resumed.lock().unwrap().as_slice(), ["sleeping"]);
    assert!(!home.path().join("space-meta.json").exists());
    #[cfg(feature = "mcp")]
    assert!(ext.connected.lock().unwrap().is_empty());

    // `create_space(reuse = true)` does not hijack an unregistered sandbox.
    let api_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api_port = api_listener.local_addr().unwrap().port();
    rt.ports
        .lock()
        .unwrap()
        .insert("fresh-reuse".into(), [(8080, api_port)].into());
    let created = spaces
        .create(SpaceCreate {
            on: Some(On::Local),
            image: Some(IMAGE.into()),
            name: Some("fresh-reuse".into()),
            reuse: true,
            services: [("api".into(), 8080)].into(),
            spacesd: Some(false),
            timeout: Some(Duration::from_secs(5)),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(!created.reused());
    assert_eq!(created.ready().unwrap().id, "local:fresh-reuse");

    // Registering an already-listed local sandbox does not duplicate it; the
    // registered record wins.
    spaces
        .registry()
        .upsert(
            cua_proto::daemon::v1::Space {
                id: "local:local-demo".into(),
                name: "demo-registered".into(),
                spacesd_version: "1.2.3".into(),
                ..Default::default()
            },
            Default::default(),
        )
        .unwrap();
    let after_reg = spaces.list().unwrap();
    let matches: Vec<_> = after_reg
        .iter()
        .filter(|s| s.id == "local:local-demo")
        .collect();
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0].name, "demo-registered");
    assert_eq!(matches[0].spacesd_version, "1.2.3");

    // Deleting a sandbox removes it from the list.
    sandboxes.delete("plain-box").await.unwrap();
    assert!(
        !spaces
            .list()
            .unwrap()
            .iter()
            .any(|s| s.id == "local:plain-box")
    );
    spaces.delete("sleeping").await.unwrap();
    assert!(
        !spaces
            .list()
            .unwrap()
            .iter()
            .any(|s| s.id == "local:sleeping")
    );
}

#[test]
fn spaces_builder_home_scopes_default_sandbox_state_dir() {
    let home = tempfile::tempdir().unwrap();
    write_state(
        &home.path().join("sandboxes"),
        "scoped-demo",
        serde_json::json!({
            "name": "scoped-demo",
            "runtime_type": "gvisor",
            "image": {},
            "host": "127.0.0.1",
            "api_port": 3211,
            "os_type": "linux",
            "status": "running",
            "created_at": "2026-10-07T10:31:14+00:00",
        }),
    );
    let spaces = Spaces::builder().home(home.path()).build();
    let ids: Vec<String> = spaces.list().unwrap().into_iter().map(|s| s.id).collect();
    assert_eq!(ids, ["local:scoped-demo"]);

    let empty = tempfile::tempdir().unwrap();
    let isolated = Spaces::builder().home(empty.path()).build();
    assert!(isolated.list().unwrap().is_empty());
}

#[cfg(feature = "spaces-agents")]
#[tokio::test]
async fn shared_unregistered_local_sandbox_reattaches_after_boot_and_remove_has_no_side_effects() {
    use cua_host::testing::FakeRelay;
    use cua_spaces::{RelayAccount, relay::StaticToken};

    let relay = FakeRelay::start().await;
    relay.add_account("ada-token", "ada", Some("ada@example.com"));
    let srv = MockServer::start(MockAuth {
        token: Some(TOKEN.into()),
        ..Default::default()
    })
    .await;
    srv.state.advertise(&["relay_attach"]);

    let rt = Arc::new(FakeRuntime::default());
    rt.ports
        .lock()
        .unwrap()
        .insert("shared-box".into(), [(3211, srv.addr.port())].into());
    let home = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let sandboxes = Sandboxes::builder()
        .local(rt.clone())
        .state_dir(state.path())
        .build();
    let mut builder = Spaces::builder()
        .home(home.path())
        .sandboxes(sandboxes.clone())
        .relay(RelayAccount::new(
            &relay.url,
            Arc::new(StaticToken("ada-token".into())),
        ));
    #[cfg(feature = "mcp")]
    let ext = Arc::new(RecordingExtension::default());
    #[cfg(feature = "mcp")]
    {
        builder = builder.extension(ext.clone());
    }
    let spaces = builder.build();

    let mut opts = CreateOptions::new(ProviderKind::Local, IMAGE).name("shared-box");
    opts.env_token = Some(TOKEN.into());
    opts.spacesd = Some(false);
    sandboxes.create(opts).await.unwrap();

    let watch_online = || {
        let mock_state = srv.state.clone();
        let relay_handle = relay.clone();
        tokio::spawn(async move {
            for _ in 0..400 {
                if let Some(a) = mock_state.relay_attached.lock().unwrap().clone() {
                    relay_handle.set_online(&a.machine_id, true, "0.1.0");
                    return a;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("expected relay_attach request");
        })
    };

    let online = watch_online();
    let reg = spaces.relay_register("local:shared-box").await.unwrap();
    let initial = online.await.unwrap();
    assert_eq!(initial.machine_id, reg.machine);
    assert!(reg.online);
    assert!(!home.path().join("spaces.json").exists());

    // `remove` on an unregistered local sandbox must fail without dropping its
    // connection, lifetime entry, or relay attachment.
    let lifetimes_path = home.path().join("space-lifetimes.json");
    let lifetimes_body = serde_json::json!({
        "local:shared-box": {"expires_at_unix": 4_102_444_800u64, "on_expire": "suspend"}
    })
    .to_string();
    std::fs::write(&lifetimes_path, &lifetimes_body).unwrap();
    let shared_before = std::fs::read_to_string(home.path().join("shared-spaces.json")).unwrap();
    let err = spaces.remove("local:shared-box").await.unwrap_err();
    assert!(matches!(err, cua_spaces::Error::NotFound(_)), "{err}");
    assert_eq!(
        std::fs::read_to_string(&lifetimes_path).unwrap(),
        lifetimes_body
    );
    assert_eq!(
        std::fs::read_to_string(home.path().join("shared-spaces.json")).unwrap(),
        shared_before
    );
    assert!(relay.machine(&reg.machine).is_some());
    assert!(srv.state.relay_attached.lock().unwrap().is_some());
    #[cfg(feature = "mcp")]
    assert!(ext.dropped.lock().unwrap().is_empty());

    // After stop + start, the guest forgot its relay attachment and must be
    // re-attached without registering the Space or firing `notify_connected`.
    spaces.stop("local:shared-box").await.unwrap();
    *srv.state.relay_attached.lock().unwrap() = None;
    relay.set_online(&reg.machine, false, "0.1.0");
    let online = watch_online();
    spaces.start("local:shared-box").await.unwrap();
    let after_start = online.await.unwrap();
    assert_eq!(after_start.machine_id, reg.machine);
    assert!(relay.machine(&reg.machine).unwrap().online);
    assert!(!home.path().join("spaces.json").exists());
    assert!(!home.path().join("space-meta.json").exists());
    #[cfg(feature = "mcp")]
    assert!(ext.connected.lock().unwrap().is_empty());

    // After resize, the guest also re-attaches without registering.
    *srv.state.relay_attached.lock().unwrap() = None;
    relay.set_online(&reg.machine, false, "0.1.0");
    let online = watch_online();
    spaces
        .resize("local:shared-box", Some(2), None, None)
        .await
        .unwrap();
    let after_resize = online.await.unwrap();
    assert_eq!(after_resize.machine_id, reg.machine);
    assert!(relay.machine(&reg.machine).unwrap().online);
    assert!(!home.path().join("spaces.json").exists());
    #[cfg(feature = "mcp")]
    assert!(ext.connected.lock().unwrap().is_empty());

    // `after_local_boot` (called after sandbox-level restart/resize) also
    // re-attaches an explicitly shared unregistered local sandbox without
    // registering it or firing `notify_connected`.
    *srv.state.relay_attached.lock().unwrap() = None;
    relay.set_online(&reg.machine, false, "0.1.0");
    let online = watch_online();
    spaces.after_local_boot("local:shared-box").await;
    let after_boot = online.await.unwrap();
    assert_eq!(after_boot.machine_id, reg.machine);
    assert!(relay.machine(&reg.machine).unwrap().online);
    assert!(!home.path().join("spaces.json").exists());
    assert!(!home.path().join("space-meta.json").exists());
    #[cfg(feature = "mcp")]
    assert!(ext.connected.lock().unwrap().is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn dead_retained_journals_do_not_hide_unrelated_local_sandboxes() {
    use std::time::{SystemTime, UNIX_EPOCH};

    let dead_pid = {
        let mut c = std::process::Command::new("true").spawn().unwrap();
        let pid = c.id();
        c.wait().unwrap();
        pid
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let rfc3339 = |secs: u64| {
        humantime::format_rfc3339_seconds(UNIX_EPOCH + Duration::from_secs(secs)).to_string()
    };

    let home = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let creating = home.path().join("creating");
    std::fs::create_dir_all(&creating).unwrap();
    let sandboxes = Sandboxes::builder().state_dir(state.path()).build();
    let spaces = Spaces::builder()
        .home(home.path())
        .sandboxes(sandboxes)
        .build();

    let add_box = |name: &str, created_secs: u64, env_token: Option<&str>| {
        let mut v = serde_json::json!({
            "name": name,
            "runtime_type": "gvisor",
            "image": {},
            "host": "127.0.0.1",
            "api_port": 3211,
            "status": "running",
            "created_at": rfc3339(created_secs),
        });
        if let Some(tok) = env_token {
            v["env_token"] = serde_json::Value::String(tok.into());
        }
        write_state(state.path(), name, v);
    };
    let add_journal = |name: &str, pid: u32, started: u64, token: &str, made: serde_json::Value| {
        std::fs::write(
            creating.join(format!("{name}.json")),
            serde_json::json!({
                "kind": "local",
                "id": format!("local:{name}"),
                "name": name,
                "pid": pid,
                "token": token,
                "spacesd": true,
                "started": started,
                "made": made,
            })
            .to_string(),
        )
        .unwrap();
    };
    let fresh =
        |name: &str| serde_json::json!([{"type": "local_sandbox", "name": name, "fresh": true}]);

    // Dead empty journal: nothing recorded as made -> visible.
    add_box("dead-empty", now - 5, Some("tok-1"));
    add_journal(
        "dead-empty",
        dead_pid,
        now - 10,
        "tok-1",
        serde_json::json!([]),
    );

    // Blank-token dead journal predating a recreated sandbox beyond the create
    // window -> visible.
    add_box("recreated-later", now - 5, Some("tok-2"));
    add_journal(
        "recreated-later",
        dead_pid,
        now - 7200,
        "",
        fresh("recreated-later"),
    );

    // Dead journal with an exact matching token after a slow pull (> 1200 s)
    // still proves ownership -> hidden.
    add_box("dead-slow-pull", now - 5, Some("tok-slow"));
    add_journal(
        "dead-slow-pull",
        dead_pid,
        now - 7200,
        "tok-slow",
        fresh("dead-slow-pull"),
    );

    // Dead journal whose sandbox was cleaned up and recreated right away -> visible.
    add_box("recreated-soon", now - 5, Some("tok-new"));
    add_journal(
        "recreated-soon",
        dead_pid,
        now - 10,
        "tok-old",
        fresh("recreated-soon"),
    );

    // Dead journal whose sandbox existed before the crashed create -> visible.
    add_box("predated-crash", now - 600, Some("tok-3"));
    add_journal(
        "predated-crash",
        dead_pid,
        now - 10,
        "tok-3",
        fresh("predated-crash"),
    );

    // Dead journal without a start timestamp -> visible.
    add_box("dead-zero-started", now - 5, None);
    add_journal(
        "dead-zero-started",
        dead_pid,
        0,
        "",
        fresh("dead-zero-started"),
    );

    // Dead journal that reused a pre-existing sandbox (`fresh: false`) -> visible.
    add_box("dead-borrowed", now - 5, Some("tok-4"));
    add_journal(
        "dead-borrowed",
        dead_pid,
        now - 10,
        "tok-4",
        serde_json::json!([{"type": "local_sandbox", "name": "dead-borrowed", "fresh": false}]),
    );

    // Dead journal matching this exact crashed create -> hidden.
    add_box("dead-matching", now - 5, Some("tok-crash"));
    add_journal(
        "dead-matching",
        dead_pid,
        now - 10,
        "tok-crash",
        fresh("dead-matching"),
    );

    // Live journal (even before `made` is recorded) -> hidden.
    add_box("live-empty", now - 5, Some("tok-live"));
    add_journal(
        "live-empty",
        std::process::id(),
        now - 10,
        "",
        serde_json::json!([]),
    );

    let mut ids: Vec<String> = spaces.list().unwrap().into_iter().map(|s| s.id).collect();
    ids.sort();
    assert_eq!(
        ids,
        [
            "local:dead-borrowed",
            "local:dead-empty",
            "local:dead-zero-started",
            "local:predated-crash",
            "local:recreated-later",
            "local:recreated-soon",
        ]
    );
    assert!(spaces.resolve("dead-empty").is_ok());
    assert!(spaces.resolve("recreated-later").is_ok());
    assert!(spaces.find("local:recreated-soon").await.is_ok());
    assert!(spaces.resolve("dead-matching").is_err());
    assert!(spaces.find("local:dead-matching").await.is_err());
    assert!(spaces.resolve("dead-slow-pull").is_err());
    assert!(spaces.find("local:dead-slow-pull").await.is_err());
    assert!(spaces.resolve("live-empty").is_err());
    assert!(spaces.find("local:live-empty").await.is_err());
}

#[tokio::test]
async fn unregistered_local_sandbox_children_not_inherited_on_name_reuse() {
    let home = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let sandboxes = Sandboxes::builder().state_dir(state.path()).build();
    let spaces = Spaces::builder()
        .home(home.path())
        .sandboxes(sandboxes)
        .build();

    let write_box = |created_at: &str| {
        write_state(
            state.path(),
            "reuse-child",
            serde_json::json!({
                "name": "reuse-child",
                "runtime_type": "gvisor",
                "image": {},
                "host": "127.0.0.1",
                "api_port": 3211,
                "status": "running",
                "created_at": created_at,
            }),
        );
    };

    write_box("2026-10-07T10:31:14+00:00");
    let expected_unix = spaces
        .find("local:reuse-child")
        .await
        .unwrap()
        .created_at_unix;
    assert!(expected_unix > 0);
    assert!(!spaces.children_on("local:reuse-child"));
    assert!(spaces.children_enabled().is_empty());

    spaces.set_children("local:reuse-child", true).unwrap();
    assert!(spaces.children_on("local:reuse-child"));
    assert_eq!(spaces.children_enabled(), ["local:reuse-child"]);
    let enabled: serde_json::Value = serde_json::from_slice(
        &std::fs::read(home.path().join(cua_spaces::children::ENABLED_FILE)).unwrap(),
    )
    .unwrap();
    assert_eq!(enabled["spaces"]["local:reuse-child"], expected_unix);

    // Metadata with `created_at_unix == 0` still falls back to local state.
    spaces
        .registry()
        .update_meta("local:reuse-child", |m| {
            m.labels.insert("env".into(), "dev".into());
        })
        .unwrap();
    assert!(spaces.children_on("local:reuse-child"));
    assert_eq!(spaces.children_enabled(), ["local:reuse-child"]);

    // While deleted (without running `forget_children_of_gone`), off.
    std::fs::remove_file(state.path().join("reuse-child.json")).unwrap();
    assert!(!spaces.children_on("local:reuse-child"));
    assert!(spaces.children_enabled().is_empty());

    // Recreated under the same name with a newer `created_at`: starts off.
    write_box("2026-10-07T10:31:15+00:00");
    assert!(!spaces.children_on("local:reuse-child"));
    assert!(spaces.children_enabled().is_empty());
}

#[tokio::test]
async fn remove_propagates_corrupt_registry_error() {
    let home = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let sandboxes = Sandboxes::builder().state_dir(state.path()).build();
    let spaces = Spaces::builder()
        .home(home.path())
        .sandboxes(sandboxes)
        .build();

    std::fs::write(home.path().join("spaces.json"), b"{not json").unwrap();
    let err = spaces.remove("local:any-box").await.unwrap_err();
    assert!(!matches!(err, cua_spaces::Error::NotFound(_)), "{err}");
    assert!(
        matches!(err, cua_spaces::Error::InvalidArgument(_)),
        "{err}"
    );
}

/// Stands in for the Cua Volume extension; a mount works until `fails`.
#[cfg(feature = "mcp")]
#[derive(Default)]
struct StubDrive {
    fails: std::sync::atomic::AtomicBool,
}

#[cfg(feature = "mcp")]
impl cua_spaces::extension::SpacesExtension for StubDrive {
    fn name(&self) -> &str {
        "drive"
    }
    fn serves(&self, tool: &str) -> bool {
        matches!(tool, "volumes.exists" | "volume.attach")
    }
    fn call_tool<'a>(
        &'a self,
        call: cua_spaces::extension::ToolCall<'a>,
    ) -> cua_spaces::extension::BoxFuture<'a, cua_spaces::Result<cua_spaces::mcp::ToolOutcome>>
    {
        Box::pin(async move {
            if call.tool == "volume.attach" && self.fails.load(std::sync::atomic::Ordering::SeqCst)
            {
                return Err(cua_spaces::Error::invalid("the guest cannot mount"));
            }
            Ok(cua_spaces::mcp::ToolOutcome::json(&serde_json::json!({})))
        })
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[cfg(feature = "mcp")]
fn mount(name: &str, path: &str) -> cua_spaces::named_volumes::VolumeMount {
    cua_spaces::named_volumes::VolumeMount {
        name: name.into(),
        path: path.into(),
        read_only: false,
        subpath: String::new(),
    }
}

/// A create of the local Space `kept` that takes an existing one, as the
/// daemon and `create_space` send it.
fn create_kept() -> SpaceCreate {
    SpaceCreate {
        image: Some(IMAGE.into()),
        on: Some(On::Local),
        name: Some("kept".into()),
        env_token: Some(TOKEN.into()),
        spacesd: Some(false),
        ..Default::default()
    }
}

/// A create over a Space that is already there, whose volumes cannot be
/// mounted, fails without deleting that Space.
#[cfg(feature = "mcp")]
#[tokio::test]
async fn a_failed_create_over_an_existing_space_does_not_delete_it() {
    let rt = Arc::new(FakeRuntime::default());
    let home = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let drive = Arc::new(StubDrive::default());
    let spaces = Spaces::builder()
        .home(home.path())
        .sandboxes(
            Sandboxes::builder()
                .local(rt.clone())
                .state_dir(state.path())
                .build(),
        )
        .extension(drive.clone())
        .build();

    let mut first = create_kept();
    first.volumes = vec![mount("work", "/mnt/work")];
    let info = spaces.create(first).await.unwrap().ready().unwrap();
    assert_eq!(info.id, "local:kept");

    drive.fails.store(true, std::sync::atomic::Ordering::SeqCst);
    let mut again = create_kept();
    again.volumes = vec![mount("other", "/mnt/other")];
    let e = spaces.create(again).await.unwrap_err();
    assert!(e.to_string().contains("cannot mount"), "{e}");

    assert_eq!(*rt.deleted.lock().unwrap(), Vec::<String>::new());
    assert!(spaces.list().unwrap().iter().any(|s| s.id == "local:kept"));
    assert_eq!(
        spaces.volume_mounts("local:kept").unwrap(),
        vec![mount("work", "/mnt/work")]
    );
}

/// A create over a Space that is already there leaves its machine's network
/// as it is, so the record keeps saying that network (and its place in its
/// tree): an agent cannot make a closed Space look open and then have it opened.
#[cfg(feature = "mcp")]
#[tokio::test]
async fn a_create_over_an_existing_space_keeps_its_recorded_network() {
    use cua_spaces::network::{NetworkPreset, NetworkSettings};

    let rt = Arc::new(FakeRuntime::default());
    let home = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let spaces = Spaces::builder()
        .home(home.path())
        .sandboxes(
            Sandboxes::builder()
                .local(rt.clone())
                .state_dir(state.path())
                .build(),
        )
        .build();

    let mut top = create_kept();
    top.name = Some("top".into());
    spaces.create(top).await.unwrap().ready().unwrap();
    let mut first = create_kept();
    first.parent = Some("local:top".into());
    first.network_settings = Some(NetworkSettings::none());
    first.labels = [("team".to_string(), "red".to_string())].into();
    spaces.create(first).await.unwrap().ready().unwrap();

    let mut again = create_kept();
    again.network_settings = Some(NetworkSettings::preset(NetworkPreset::Internet));
    again.labels = [("run".to_string(), "2".to_string())].into();
    let info = spaces.create(again).await.unwrap().ready().unwrap();
    assert_eq!(info.id, "local:kept");
    assert_eq!(
        spaces.network_info("local:kept").await.unwrap().settings,
        NetworkSettings::none()
    );
    assert_eq!(info.labels["team"], "red");
    assert_eq!(info.labels["run"], "2");
    let meta = spaces.registry().meta("local:kept").unwrap();
    assert_eq!(meta.parent.as_deref(), Some("local:top"));
    assert_eq!(meta.depth, 1);

    let opened = cua_spaces::mcp::McpServer::new(spaces.clone())
        .call(
            "network_set",
            serde_json::json!({"space": "local:kept", "network": "internet"}),
        )
        .await;
    assert!(opened.is_error);
    let why = opened.first_text().unwrap_or_default().to_string();
    assert!(why.contains("cua network set"), "{why}");
}
