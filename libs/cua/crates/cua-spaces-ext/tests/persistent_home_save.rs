// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Saving a persistent agent's home never empties it by accident: only the
//! files a run is known to have held can be deleted from the drive. Against
//! the in-process spacesd mock, with the home's scripts run by a real `sh`
//! on a temporary folder that stands in for the guest's home.
#![cfg(unix)]

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use cua_spaces::Spaces;
use cua_spaces_ext::persistent::{AgentSpec, Persistent};
use cua_spaces_ext::{SpacesDrive as _, SpacesPersistent as _};
use cua_spacesd_client::Command;
use cua_spacesd_client::testing::{MockAuth, MockServer};
use serde_json::{Value, json};

#[path = "fixtures/guest_home.rs"]
mod guest_home;

use guest_home::{GUEST_HOME, run_home_script};

/// What goes wrong between the Space and this computer.
#[derive(Clone, Copy, PartialEq)]
enum Fault {
    None,
    /// The list of files stops after its first hash, with exit code 0.
    ListingCut,
    /// The archive stops after its first file.
    ArchiveCut,
    /// The list says two files have half the largest number of bytes each.
    HugeSizes,
}

struct Fx {
    srv: MockServer,
    home: tempfile::TempDir,
    guest: tempfile::TempDir,
    spaces: Spaces,
    p: Persistent,
    fault: Arc<Mutex<Fault>>,
}

/// The archive up to the end of its first file, on a block boundary.
fn first_entry(tarball: &[u8]) -> Vec<u8> {
    let mut ar = tar::Archive::new(tarball);
    let e = ar.entries().unwrap().next().unwrap().unwrap();
    let end = (e.raw_file_position() + e.size()).next_multiple_of(512);
    tarball[..end as usize].to_vec()
}

impl Fx {
    /// `ada` in a Space without a mounted volume, her home stored as
    /// `keep.md`, `edit.md` and `drop.md` by a first run.
    async fn new() -> Fx {
        let srv = MockServer::start(MockAuth::default()).await;
        let (home, guest) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let root = guest.path().to_path_buf();
        let fault = Arc::new(Mutex::new(Fault::None));
        let faults = fault.clone();
        *srv.state.script_handler.lock().unwrap() = Some(Arc::new(move |state, line| {
            let (code, mut out, err) = run_home_script(&root, state, line)?;
            match *faults.lock().unwrap() {
                Fault::ListingCut if line.contains("--cua-manifest-hashes--") => {
                    let text = String::from_utf8(out).unwrap();
                    let (sizes, hashes) = text.split_once("--cua-manifest-hashes--\n").unwrap();
                    let first = hashes.lines().next().unwrap();
                    out = format!("{sizes}--cua-manifest-hashes--\n{first}\n").into_bytes();
                }
                Fault::HugeSizes if line.contains("--cua-manifest-hashes--") => {
                    let text = String::from_utf8(out).unwrap();
                    let (sizes, hashes) = text.split_once("--cua-manifest-hashes--\n").unwrap();
                    let sizes: String = sizes
                        .lines()
                        .map(|l| match l.split_once('\t') {
                            Some((_, path)) if !path.ends_with("drop.md") => {
                                format!("{}\t{path}\n", 1u64 << 63)
                            }
                            _ => format!("{l}\n"),
                        })
                        .collect();
                    out = format!("{sizes}--cua-manifest-hashes--\n{hashes}").into_bytes();
                }
                Fault::ArchiveCut if line.contains("tar -cf") => {
                    for (path, data) in state.files() {
                        if path.ends_with(".tar") && line.contains(&path) {
                            state.put_file(&path, first_entry(&data));
                        }
                    }
                }
                _ => {}
            }
            Some((code, out, err))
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
            fault,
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
        let manifest = self.manifest().await;
        for f in ["keep.md", "edit.md", "drop.md"] {
            assert_eq!(self.stored(f).await.as_deref(), Some(f), "{f} was lost");
            assert!(manifest.files.contains_key(f), "{f} is not recorded");
        }
    }

    async fn manifest(&self) -> cua_volume::sync::Manifest {
        let session = self.spaces.drive().session(cua_volume::Context::user());
        cua_volume::sync::manifest(&session, "agents/ada/")
            .await
            .unwrap()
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_listing_cut_short_deletes_nothing() {
    let fx = Fx::new().await;
    let before = fx.manifest().await;
    *fx.fault.lock().unwrap() = Fault::ListingCut;
    let e = fx.p.save("ada").await.unwrap_err().to_string();
    assert!(e.contains("incomplete"), "{e}");
    fx.assert_all_stored().await;
    assert_eq!(fx.manifest().await, before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sizes_that_add_up_past_the_largest_number_are_too_large() {
    let fx = Fx::new().await;
    *fx.fault.lock().unwrap() = Fault::HugeSizes;
    let e = fx.p.save("ada").await.unwrap_err().to_string();
    assert!(e.contains("the limit per transfer is"), "{e}");
    fx.assert_all_stored().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_archive_cut_short_records_nothing() {
    let fx = Fx::new().await;
    let before = fx.manifest().await;
    fx.write("edit.md", "edited");
    fx.write("new.md", "new");
    std::fs::remove_file(fx.dir().join("drop.md")).unwrap();
    *fx.fault.lock().unwrap() = Fault::ArchiveCut;
    let e = fx.p.save("ada").await.unwrap_err().to_string();
    assert!(e.contains("archive is incomplete"), "{e}");
    fx.assert_all_stored().await;
    assert_eq!(fx.manifest().await, before);
    // The next save sends all of it.
    *fx.fault.lock().unwrap() = Fault::None;
    let t = fx.p.save("ada").await.unwrap();
    assert_eq!((t.files, t.removed), (2, 1), "{t:?}");
    assert_eq!(fx.stored("edit.md").await.as_deref(), Some("edited"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn files_named_like_options_are_saved_and_restored() {
    let fx = Fx::new().await;
    let names = [
        "-flag",
        "--checkpoint=1",
        "--checkpoint-action=exec=touch pwned",
    ];
    for n in names {
        fx.write(n, n);
    }
    assert_eq!(fx.p.save("ada").await.unwrap().files, 3);
    for n in names {
        assert_eq!(fx.stored(n).await.as_deref(), Some(n));
    }
    assert!(!fx.dir().join("pwned").exists());
    // Every list sent to the Space names files, never options.
    let files = fx.srv.state.files();
    let mut lists = files
        .iter()
        .filter(|(p, _)| p.ends_with(".list"))
        .peekable();
    assert!(lists.peek().is_some());
    for (_, list) in lists {
        let list = std::str::from_utf8(list).unwrap();
        assert!(list.lines().all(|l| l.starts_with("./")), "{list}");
    }
    fx.lose_folder();
    fx.start().await;
    for n in names {
        assert_eq!(std::fs::read_to_string(fx.dir().join(n)).unwrap(), n);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_paused_agent_forgets_how_its_run_kept_the_home() {
    let fx = Fx::new().await;
    fx.write("new.md", "new");
    assert_eq!(fx.p.pause("ada").await.unwrap().saved.unwrap().files, 1);
    let rec = fx.p.get("ada").unwrap();
    assert_eq!((rec.run_id, rec.home_route), (None, None));
    let list = fx.home.path().join("persistent/homes/ada.json");
    assert!(!list.exists());
    // Its folder is not the home any more: nothing is saved from it.
    fx.lose_folder();
    assert_eq!(fx.p.save("ada").await.unwrap(), Default::default());
    fx.assert_all_stored().await;
    // A resume fills it again.
    fx.p.resume("ada", None).await.unwrap();
    assert!(fx.dir().join("new.md").exists() && list.exists());
}
