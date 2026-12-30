// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! "Teleport an app with files" sends what the user approved and opens it
//! where the Space put it, against an in-process mock spacesd that keeps
//! both files when a name is taken.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use cua_spaces::error::Error;
use cua_spaces::{Space, Spaces};
use cua_spaces_ext::teleport::{AppSessions, providers::FakeHost};
use cua_spaces_ext::teleport_app::{
    CatalogEntry, Consent, PlanOptions, PlanStep, RunReport, SpaceAppTeleport as _, TeleportPlan,
};
use cua_spacesd_client::testing::{MockAuth, MockServer};
use cua_teleport::ux::{Capability, InstallSource, Launch, MoveKind};

const DEST: &str = "/home/cua/Downloads/Teleported";

struct Rig {
    host: tempfile::TempDir,
    _reg: tempfile::TempDir,
    mock: MockServer,
    space: Space,
    sessions: Arc<AppSessions>,
}

impl Rig {
    async fn new() -> Self {
        let mock = MockServer::start(MockAuth::default()).await;
        *mock.state.script_handler.lock().unwrap() = Some(Arc::new(|_, line: &str| {
            if line == "uname -m" {
                return Some((0, b"aarch64\n".to_vec(), vec![]));
            }
            line.contains("fixture-editor").then(|| (0, vec![], vec![]))
        }));
        let reg = tempfile::tempdir().unwrap();
        let spaces = Spaces::builder()
            .home(reg.path())
            .operator_display(Arc::new(cua_spaces::operator::NoDisplay))
            .probe_timeout(Duration::from_secs(20))
            .build();
        let info = spaces
            .add(&mock.url(), None, Some("target".into()))
            .await
            .unwrap();
        let space = spaces.space(&info.id).await.unwrap();
        let host = tempfile::tempdir().unwrap();
        let sessions = Arc::new(AppSessions::with_host(Arc::new(
            FakeHost::new().with_home(host.path()),
        )));
        Self {
            host,
            _reg: reg,
            mock,
            space,
            sessions,
        }
    }

    /// Writes a host file and returns its path.
    fn write(&self, rel: &str, body: &str) -> String {
        let p = self.host.path().join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, body).unwrap();
        text(&p)
    }

    async fn plan(&self, files: &[&String]) -> TeleportPlan {
        let mut o = PlanOptions::new(MoveKind::AppWithFiles);
        o.files = files.iter().map(|f| f.to_string()).collect();
        self.space
            .plan_app_teleport(self.sessions.clone(), &editor(), &o)
            .await
            .unwrap()
    }

    async fn run(&self, plan: TeleportPlan, exclude: &[&String]) -> RunReport {
        let approved = plan
            .approve(Consent {
                approved: true,
                exclude: exclude.iter().map(|k| k.to_string()).collect(),
                ..Default::default()
            })
            .unwrap();
        self.space
            .run_app_teleport(self.sessions.clone(), &approved, |_| {})
            .await
            .unwrap()
    }

    /// Asserts the editor was started once, with exactly `files`.
    fn assert_opened(&self, files: &[&str]) {
        let lines: Vec<String> = self
            .mock
            .state
            .started_processes()
            .into_iter()
            .flat_map(|p| p.config.unwrap_or_default().args)
            .filter(|a| a.contains("fixture-editor"))
            .collect();
        assert_eq!(lines.len(), 1, "{lines:?}");
        let want = ["fixture-editor", "--new-window"]
            .iter()
            .chain(files)
            .map(|a| cua_agents::quote(a))
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            lines[0].ends_with(&format!("exec {want}")),
            "{} does not run {want}",
            lines[0]
        );
    }

    fn guest(&self, path: &str) -> Option<String> {
        self.mock
            .state
            .file(path)
            .map(|b| String::from_utf8(b).unwrap())
    }

    /// Every guest file under the Teleported folder, sorted.
    fn landed(&self) -> Vec<String> {
        let mut v: Vec<String> = self
            .mock
            .state
            .files()
            .into_iter()
            .filter_map(|(p, _)| p.strip_prefix(&format!("{DEST}/")).map(String::from))
            .collect();
        v.sort();
        v
    }
}

fn text(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

/// An app the Space already has, which opens files.
fn editor() -> CatalogEntry {
    CatalogEntry {
        id: "fixture-editor".into(),
        name: "Fixture Editor".into(),
        host_path: None,
        host_app_id: None,
        version: None,
        icon: None,
        capability: Capability::InstallOnly,
        reason: None,
        moves: vec![MoveKind::AppOnly, MoveKind::AppWithFiles],
        provider_id: None,
        sensitive_groups: vec![],
        install: Some(InstallSource::Space),
        launch: Some(Launch {
            bin: "fixture-editor".into(),
            args: vec!["--new-window".into()],
            terminal: false,
        }),
        last_used_ms: None,
    }
}

#[tokio::test]
async fn a_renamed_upload_opens_instead_of_the_file_already_there() {
    let r = Rig::new().await;
    let old = format!("{DEST}/report.docx");
    r.mock.state.put_file(&old, b"old".to_vec());
    let report = r.write("report.docx", "new");
    let out = r.run(r.plan(&[&report]).await, &[]).await;
    let new = format!("{DEST}/report (1).docx");
    assert_eq!(
        (out.sent[0].source.as_str(), out.sent[0].dest.as_str()),
        (report.as_str(), new.as_str())
    );
    r.assert_opened(&[&new]);
    assert_eq!(r.guest(&new).as_deref(), Some("new"));
    assert_eq!(r.guest(&old).as_deref(), Some("old"));
}

#[tokio::test]
async fn files_with_the_same_name_each_open_where_they_landed() {
    let r = Rig::new().await;
    let a = r.write("a/report.docx", "from a");
    let b = r.write("b/report.docx", "from b");
    let out = r.run(r.plan(&[&a, &b]).await, &[]).await;
    let (first, second) = (
        format!("{DEST}/report.docx"),
        format!("{DEST}/report (1).docx"),
    );
    r.assert_opened(&[&first, &second]);
    assert_eq!(r.guest(&first).as_deref(), Some("from a"));
    assert_eq!(r.guest(&second).as_deref(), Some("from b"));
    assert_eq!(out.sent.len(), 2);
}

#[tokio::test]
async fn unticked_files_and_folders_never_reach_the_space() {
    let r = Rig::new().await;
    let keep = r.write("keep.txt", "keep");
    let secret = r.write("secret.txt", "secret");
    r.write("private/diary.txt", "diary");
    let private = text(&r.host.path().join("private"));
    // A file unticked inside a folder that stays ticked.
    r.write("project/main.rs", "main");
    let nested = r.write("project/token.txt", "token");
    let project = text(&r.host.path().join("project"));
    let plan = r.plan(&[&keep, &secret, &private, &project, &nested]).await;
    r.run(plan, &[&secret, &private, &nested]).await;
    assert_eq!(r.landed(), ["keep.txt", "project/main.rs"]);
    r.assert_opened(&[&format!("{DEST}/keep.txt"), &format!("{DEST}/project")]);
}

#[tokio::test]
async fn with_every_file_unticked_the_app_opens_empty() {
    let r = Rig::new().await;
    let a = r.write("a.txt", "a");
    let out = r.run(r.plan(&[&a]).await, &[&a]).await;
    assert!(out.sent.is_empty() && out.launched);
    assert!(r.landed().is_empty());
    r.assert_opened(&[]);
}

/// The runner's own check: a step holding a path the consent does not list
/// is refused before anything is sent, even beside an approved one.
#[tokio::test]
async fn the_runner_refuses_paths_outside_the_consent() {
    let r = Rig::new().await;
    let ok = r.write("ok.txt", "ok");
    let extra = r.write("extra.txt", "extra");
    let plan = r.plan(&[&ok]).await;
    let step = |sends: bool, files: Vec<String>| match sends {
        true => PlanStep::SendFiles {
            paths: files,
            subdir: "Teleported".into(),
        },
        false => PlanStep::Launch {
            bin: "fixture-editor".into(),
            args: vec![],
            files,
            terminal: false,
        },
    };
    let both = || vec![ok.clone(), extra.clone()];
    for (step, refused) in [
        (step(true, both()), true),
        (step(false, both()), true),
        // Approved, but nothing was sent yet: no path to open.
        (step(false, vec![ok.clone()]), false),
    ] {
        let mut report = RunReport::default();
        let e = r
            .space
            .run_step(
                &r.sessions,
                &plan,
                &step,
                "/home/cua",
                &mut report,
                &mut |_, _, _, _| {},
            )
            .await
            .unwrap_err();
        match e {
            Error::TeleportRefused(m) if refused => assert!(m.contains(&extra), "{m}"),
            Error::Transfer(m) if !refused => assert!(m.contains(&ok), "{m}"),
            e => panic!("{e}"),
        }
        assert!(report.sent.is_empty() && !report.launched);
    }
    assert!(r.landed().is_empty());
    assert!(
        !r.mock
            .state
            .started_processes()
            .into_iter()
            .flat_map(|p| p.config.unwrap_or_default().args)
            .any(|a| a.contains("fixture-editor"))
    );
}
