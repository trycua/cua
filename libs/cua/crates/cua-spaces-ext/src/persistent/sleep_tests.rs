// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! A Space with two agents sleeps, wakes for one of them and sleeps again,
//! on a fake local runtime whose one instance is the in-process spacesd
//! mock.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use cua_sandbox_core::placement::On;
use cua_sandbox_core::{
    InstanceStatus, LocalEndpoints, LocalInstance, LocalRuntime, LocalStartSpec, LocalSummary,
    PowerControl, RuntimeError, Sandboxes,
};
use cua_spaces::sleep::LABEL_SLEEP;
use cua_spaces::{SpaceCreate, Spaces};
use cua_spacesd_client::testing::{MockAuth, MockServer};

use super::*;
use crate::SpacesPersistent as _;
use crate::persistent::{AgentSpec, home};

#[path = "../../tests/fixtures/guest_home.rs"]
mod guest_home;

/// One instance, on or off.
struct FakeRuntime {
    port: u16,
    status: Mutex<Option<InstanceStatus>>,
}

impl FakeRuntime {
    async fn turn_on(&self, name: &str) -> std::result::Result<LocalInstance, RuntimeError> {
        *self.status.lock().unwrap() = Some(InstanceStatus::Running);
        Ok(LocalInstance {
            name: name.into(),
            backend: "gvisor".into(),
            status: InstanceStatus::Running,
            endpoints: self.endpoints(name).await?,
        })
    }
}

#[async_trait]
impl LocalRuntime for FakeRuntime {
    fn backend(&self) -> String {
        "gvisor".into()
    }
    fn power_control(&self, _backend: &str) -> Option<PowerControl> {
        Some(PowerControl::Suspend)
    }
    async fn start(
        &self,
        spec: &LocalStartSpec,
    ) -> std::result::Result<LocalInstance, RuntimeError> {
        self.turn_on(&spec.name).await
    }
    async fn stop(&self, _name: &str) -> std::result::Result<(), RuntimeError> {
        *self.status.lock().unwrap() = Some(InstanceStatus::Stopped);
        Ok(())
    }
    async fn resume(&self, name: &str) -> std::result::Result<LocalInstance, RuntimeError> {
        self.turn_on(name).await
    }
    async fn list(&self) -> std::result::Result<Vec<LocalSummary>, RuntimeError> {
        Ok(vec![])
    }
    async fn status(&self, name: &str) -> std::result::Result<InstanceStatus, RuntimeError> {
        let status = self.status.lock().unwrap().clone();
        status.ok_or_else(|| RuntimeError::NotFound(name.into()))
    }
    async fn delete(&self, _name: &str) -> std::result::Result<(), RuntimeError> {
        *self.status.lock().unwrap() = None;
        Ok(())
    }
    async fn endpoints(&self, _name: &str) -> std::result::Result<LocalEndpoints, RuntimeError> {
        Ok(LocalEndpoints {
            host: "127.0.0.1".into(),
            ports: [(3211u16, self.port)].into(),
            ..Default::default()
        })
    }
}

const SPACE: &str = "local:room";

struct Fx {
    srv: MockServer,
    _home: tempfile::TempDir,
    _state: tempfile::TempDir,
    guest: tempfile::TempDir,
    spaces: Spaces,
    p: Persistent,
}

impl Fx {
    async fn new() -> Fx {
        let srv = MockServer::start(MockAuth::default()).await;
        let [home, state, guest] = [(); 3].map(|_| tempfile::tempdir().unwrap());
        let root = guest.path().to_path_buf();
        *srv.state.script_handler.lock().unwrap() = Some(Arc::new(move |state, line| {
            guest_home::run_home_script(&root, state, line)
        }));
        let rt = Arc::new(FakeRuntime {
            port: srv.addr.port(),
            status: Mutex::new(None),
        });
        let sandboxes = Sandboxes::builder()
            .local(rt)
            .state_dir(state.path())
            .build();
        let spaces = crate::register(
            Spaces::builder().home(home.path()).sandboxes(sandboxes),
            cua_volume::Drive::open_local(home.path()),
            None,
        )
        .build();
        let info = spaces
            .create(SpaceCreate {
                on: Some(On::Local),
                image: Some("cua-e2e-local/linux:docker-local-arm64".into()),
                spacesd: Some(true),
                name: Some("room".into()),
                timeout: Some(Duration::from_secs(20)),
                labels: [(LABEL_SLEEP.to_string(), "auto".to_string())].into(),
                ..Default::default()
            })
            .await
            .unwrap()
            .ready()
            .unwrap();
        assert_eq!(info.id, SPACE);
        let p = spaces.persistent();
        for name in ["ada", "bob"] {
            p.create(AgentSpec {
                name: name.into(),
                harness: "claude-code".into(),
                space: SPACE.into(),
                ..Default::default()
            })
            .unwrap();
        }
        Fx {
            srv,
            _home: home,
            _state: state,
            guest,
            spaces,
            p,
        }
    }

    fn dir(&self, name: &str) -> PathBuf {
        self.guest.path().join("cua-volume/agents").join(name)
    }

    /// Starts `name` on a copy of its home, and has it write `file`.
    async fn work(&self, name: &str, file: &str) {
        let restored = self.p.start(name, "hello").await.unwrap().restored.unwrap();
        assert!(!restored.offline && !restored.mounted, "{restored:?}");
        std::fs::write(self.dir(name).join(file), file).unwrap();
    }

    /// Sleeps, and loses what the Space held in memory.
    async fn sleep(&self) {
        let records = self.p.list().unwrap();
        let members: Vec<&AgentRecord> = records.iter().collect();
        self.p.sleep_space(SPACE, &members).await.unwrap();
        assert_eq!(self.spaces.power_of(SPACE).1, "stopped");
        self.srv.state.forget_processes();
        std::fs::remove_dir_all(self.guest.path().join("cua-volume")).unwrap();
    }

    fn assert_forgotten(&self, name: &str) {
        let rec = self.p.get(name).unwrap();
        assert_eq!((rec.run_id, rec.home_route), (None, None), "{name}");
        let list = home::Restored::path(&self.p.dir, name);
        assert!(!list.exists(), "{name}");
    }

    async fn stored(&self, key: &str) -> Option<String> {
        let session = self.spaces.drive().session(cua_volume::Context::user());
        let read = session.read(&format!("agents/{key}"), None).await;
        read.ok()
            .map(|(b, _)| String::from_utf8(b.to_vec()).unwrap())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_member_that_did_not_run_since_the_wake_keeps_its_home() {
    let fx = Fx::new().await;
    fx.work("ada", "ada.md").await;
    fx.work("bob", "bob.md").await;
    fx.sleep().await;
    for name in ["ada", "bob"] {
        fx.assert_forgotten(name);
    }
    // Only bob gets a message.
    fx.work("bob", "more.md").await;
    assert_eq!(fx.spaces.power_of(SPACE).1, "running");
    assert!(fx.dir("bob").join("bob.md").exists());
    assert!(!fx.dir("ada").exists());
    fx.sleep().await;
    for name in ["ada", "bob"] {
        fx.assert_forgotten(name);
    }
    for key in ["ada/ada.md", "bob/bob.md", "bob/more.md"] {
        let file = key.split_once('/').unwrap().1;
        assert_eq!(fx.stored(key).await.as_deref(), Some(file), "{key}");
    }
    // Ada comes back to all of it.
    fx.work("ada", "later.md").await;
    assert!(fx.dir("ada").join("ada.md").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_started_since_the_sleep_is_not_forgotten() {
    let fx = Fx::new().await;
    fx.work("ada", "ada.md").await;
    let old = fx.p.get("ada").unwrap();
    fx.work("ada", "ada.md").await;
    let new = fx.p.get("ada").unwrap();
    assert_ne!(old.run_id, new.run_id);
    fx.p.forget_runs(&old).unwrap();
    let rec = fx.p.get("ada").unwrap();
    assert_eq!(
        (&rec.run_id, &rec.home_route),
        (&new.run_id, &new.home_route)
    );
    assert!(home::Restored::path(&fx.p.dir, "ada").exists());
}
