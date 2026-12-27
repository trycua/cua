// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Saving a persistent agent's home never empties it by accident: only the
//! files a run is known to have held can be deleted from the drive. Against
//! the in-process spacesd mock, with the home's scripts run by a real `sh`
//! on a temporary folder that stands in for the guest's home.
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use cua_spaces::Spaces;
use cua_spaces_ext::persistent::{AgentSpec, Persistent};
use cua_spaces_ext::{SpacesDrive as _, SpacesPersistent as _};
use cua_spacesd_client::Command;
use cua_spacesd_client::testing::{MockAuth, MockServer, MockState};
use serde_json::{Value, json};

const GUEST_HOME: &str = "/home/cua";
const HOME: &str = "/home/cua/cua-volume/agents/ada";

struct Fx {
    srv: MockServer,
    home: tempfile::TempDir,
    guest: tempfile::TempDir,
    spaces: Spaces,
    p: Persistent,
}

/// Runs the scripts that touch agent homes on `root`. The archives and lists
/// they exchange with the host go through the mock's own files.
fn run_home_script(root: &Path, state: &MockState, line: &str) -> Option<(i32, Vec<u8>, Vec<u8>)> {
    if !line.contains("/cua-volume/agents/") {
        return None;
    }
    let real = |p: &str| PathBuf::from(p.replacen(GUEST_HOME, root.to_str().unwrap(), 1));
    for (path, data) in state.files() {
        // Only what this script reads: an older upload is long removed.
        if path.starts_with(&format!("{HOME}/.cua-")) && line.contains(&path) {
            std::fs::create_dir_all(real(&path).parent().unwrap()).unwrap();
            std::fs::write(real(&path), data).unwrap();
        }
    }
    let out = std::process::Command::new("sh")
        .args(["-c", &line.replace(GUEST_HOME, root.to_str().unwrap())])
        .output()
        .unwrap();
    for e in std::fs::read_dir(real(HOME)).into_iter().flatten() {
        let name = e.unwrap().file_name().into_string().unwrap();
        if name.starts_with(".cua-save-") && name.ends_with(".tar") {
            let path = format!("{HOME}/{name}");
            state.put_file(&path, std::fs::read(real(&path)).unwrap());
        }
    }
    // The mock keeps its own record of the folders a start makes.
    if line.contains("mkdir") {
        return None;
    }
    Some((out.status.code().unwrap_or(-1), out.stdout, out.stderr))
}

impl Fx {
    /// `ada` in a Space without a mounted volume, her home stored as
    /// `keep.md`, `edit.md` and `drop.md` by a first run.
    async fn new() -> Fx {
        let srv = MockServer::start(MockAuth::default()).await;
        let (home, guest) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let root = guest.path().to_path_buf();
        *srv.state.script_handler.lock().unwrap() = Some(Arc::new(move |state, line| {
            run_home_script(&root, state, line)
        }));
        let drive = cua_volume::Drive::open_local(home.path());
        let spaces =
            cua_spaces_ext::register(Spaces::builder().home(home.path()), drive, None).build();
        let info = spaces
            .add(&format!("http://{}", srv.addr), None, Some("room".into()))
            .await
            .unwrap();
        let p = spaces.persistent();
        p.create(AgentSpec {
            name: "ada".into(),
            harness: "claude-code".into(),
            space: info.id.clone(),
            ..Default::default()
        })
        .unwrap();
        let fx = Fx {
            srv,
            home,
            guest,
            spaces,
            p,
        };
        fx.start().await;
        for f in ["keep.md", "edit.md", "drop.md"] {
            fx.write(f, f);
        }
        let t = fx.p.save("ada").await.unwrap();
        assert_eq!((t.files, t.removed), (3, 0), "{t:?}");
        fx.assert_all_stored().await;
        fx
    }

    async fn start(&self) {
        let d = self.p.start("ada", "hello").await.unwrap();
        let restored = d.restored.unwrap();
        assert!(!restored.offline && !restored.mounted, "{restored:?}");
    }

    fn dir(&self) -> PathBuf {
        self.guest.path().join("cua-volume/agents/ada")
    }

    fn write(&self, rel: &str, body: &str) {
        std::fs::write(self.dir().join(rel), body).unwrap();
    }

    /// The home's folder is gone from the Space.
    fn lose_folder(&self) {
        std::fs::remove_dir_all(self.dir()).unwrap();
    }

    async fn stored(&self, rel: &str) -> Option<String> {
        self.spaces
            .drive()
            .session(cua_volume::Context::user())
            .read(&format!("agents/ada/{rel}"), None)
            .await
            .ok()
            .map(|(b, _)| String::from_utf8(b.to_vec()).unwrap())
    }

    /// Every file is stored and the manifest still records it.
    async fn assert_all_stored(&self) {
        let session = self.spaces.drive().session(cua_volume::Context::user());
        let manifest = cua_volume::sync::manifest(&session, "agents/ada/")
            .await
            .unwrap();
        for f in ["keep.md", "edit.md", "drop.md"] {
            assert_eq!(self.stored(f).await.as_deref(), Some(f), "{f} was lost");
            assert!(manifest.files.contains_key(f), "{f} is not recorded");
        }
    }

    fn edit_record(&self, f: impl FnOnce(&mut Value)) {
        let path = self.home.path().join("persistent/agents.json");
        let mut all: Vec<Value> = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        f(&mut all[0]);
        std::fs::write(&path, serde_json::to_vec(&all).unwrap()).unwrap();
    }

    /// Makes the current run one that works on a mounted volume, which this
    /// Space no longer has (`volume_flush_agent` answers `false`).
    /// `recorded`: whether the run's start recorded that.
    fn run_on_lost_volume(&self, recorded: bool) {
        let run = self.p.get("ada").unwrap().run_id.unwrap();
        let path = format!("{GUEST_HOME}/.cua/agents/{run}/meta.json");
        let mut meta: Value = serde_json::from_slice(&self.srv.state.file(&path).unwrap()).unwrap();
        meta["cwd"] = json!("/volume/agents/ada/work");
        self.srv
            .state
            .put_file(&path, meta.to_string().into_bytes());
        self.edit_record(|r| {
            let r = r.as_object_mut().unwrap();
            r.remove("home_route");
            if recorded {
                r.insert("home_route".into(), json!({"kind": "volume"}));
            }
        });
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_missing_home_folder_is_an_error_and_deletes_nothing() {
    let fx = Fx::new().await;
    fx.lose_folder();
    let e = fx.p.save("ada").await.unwrap_err().to_string();
    assert!(e.contains("the home folder is missing"), "{e}");
    fx.assert_all_stored().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_on_a_lost_volume_is_never_saved_from_the_copy_folder() {
    for recorded in [true, false] {
        let fx = Fx::new().await;
        fx.run_on_lost_volume(recorded);
        // A copy folder left by an earlier run is not this run's home.
        fx.write("keep.md", "stale");
        for folder in ["stale", "missing"] {
            if folder == "missing" {
                fx.lose_folder();
            }
            let saved = fx.p.save("ada").await;
            fx.assert_all_stored().await;
            let e = saved.unwrap_err().to_string();
            assert!(e.contains("it is on Cua Volume"), "{folder}: {e}");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_to_a_run_on_a_lost_volume_keeps_the_home() {
    let fx = Fx::new().await;
    fx.run_on_lost_volume(true);
    fx.lose_folder();
    let run = fx.p.get("ada").unwrap().run_id.unwrap();
    let state = json!({"status": "idle", "turn": 1}).to_string();
    fx.srv.state.put_file(
        &format!("{GUEST_HOME}/.cua/agents/{run}/state.json"),
        state.into_bytes(),
    );
    // Its process waits for messages.
    let space = fx.p.get("ada").unwrap().space;
    let space = fx.spaces.space(&space).await.unwrap();
    let runner = Command::new("sleep")
        .arg("600000")
        .tag(format!("cua-agent/{run}"));
    let _runner = space.spacesd().unwrap().spawn(runner).await.unwrap();
    // The old run ends and a new one starts on a copy of the whole home.
    let d = fx.p.send("ada", "again").await.unwrap();
    assert!(d.started && d.run_id != run, "{d:?}");
    fx.assert_all_stored().await;
    for f in ["keep.md", "edit.md", "drop.md"] {
        assert_eq!(std::fs::read_to_string(fx.dir().join(f)).unwrap(), f);
    }
    // Its saves are the copy's again.
    fx.write("new.md", "new");
    assert_eq!(fx.p.save("ada").await.unwrap().files, 1);
    fx.assert_all_stored().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pausing_a_run_on_a_lost_volume_keeps_the_home() {
    let fx = Fx::new().await;
    fx.run_on_lost_volume(true);
    fx.lose_folder();
    let report = fx.p.pause("ada").await;
    fx.assert_all_stored().await;
    assert!(report.unwrap().saved.unwrap().mounted);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_folder_this_run_did_not_restore_deletes_nothing() {
    let fx = Fx::new().await;
    // The Space came back with an empty folder, and the list of restored
    // files is another run's.
    fx.lose_folder();
    std::fs::create_dir_all(fx.dir()).unwrap();
    fx.edit_record(|r| r["home_route"] = json!({"kind": "copy", "restored": "another-run"}));
    fx.write("new.md", "new");
    let t = fx.p.save("ada").await.unwrap();
    fx.assert_all_stored().await;
    assert_eq!((t.files, t.removed), (1, 0), "{t:?}");
    assert_eq!(fx.stored("new.md").await.as_deref(), Some("new"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restored_copy_saves_its_edits_and_deletions() {
    let fx = Fx::new().await;
    // A new Space: the folder is filled from the drive.
    fx.lose_folder();
    fx.start().await;
    assert_eq!(
        std::fs::read_to_string(fx.dir().join("drop.md")).unwrap(),
        "drop.md"
    );
    fx.write("edit.md", "edited");
    fx.write("new.md", "new");
    std::fs::remove_file(fx.dir().join("drop.md")).unwrap();
    let t = fx.p.save("ada").await.unwrap();
    assert_eq!((t.files, t.removed, t.unchanged), (2, 1, 1), "{t:?}");
    assert_eq!(fx.stored("keep.md").await.as_deref(), Some("keep.md"));
    assert_eq!(fx.stored("edit.md").await.as_deref(), Some("edited"));
    assert_eq!(fx.stored("new.md").await.as_deref(), Some("new"));
    assert_eq!(fx.stored("drop.md").await, None);
    // A file the run itself added and saved can be deleted by it too.
    std::fs::remove_file(fx.dir().join("new.md")).unwrap();
    let t = fx.p.save("ada").await.unwrap();
    assert_eq!((t.files, t.removed, t.unchanged), (0, 1, 2), "{t:?}");
    assert_eq!(fx.stored("new.md").await, None);
}
