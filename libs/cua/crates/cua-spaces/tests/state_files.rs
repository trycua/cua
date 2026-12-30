//! The small files in the Spaces home that the daemon, the app and an SDK
//! all change: no process's change is lost, and a damaged file is kept.

use cua_sandbox_core::testing::McpTestServer;
use cua_spaces::Spaces;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::Duration;

const PROCESSES: usize = 6;
const EACH: usize = 40;
/// Set for the processes [`run`] starts: which one it is, and the home.
const WRITER: &str = "CUA_TEST_STATE_WRITER";
const HOME: &str = "CUA_TEST_STATE_HOME";

fn space(writer: usize, n: usize) -> String {
    format!("direct:127.0.0.1:{}", 10_000 + writer * EACH + n)
}

fn spaces(home: &Path) -> Spaces {
    Spaces::builder().home(home).build()
}

/// Runs this file's test `name` in [`PROCESSES`] processes at once, each as
/// one writer.
fn run(name: &str, home: &Path) {
    let children: Vec<Child> = (0..PROCESSES)
        .map(|w| {
            Command::new(std::env::current_exe().unwrap())
                .args([name, "--exact", "--nocapture"])
                .env(WRITER, w.to_string())
                .env(HOME, home)
                .spawn()
                .unwrap()
        })
        .collect();
    for mut c in children {
        assert!(c.wait().unwrap().success());
    }
}

/// The writer this process is, when [`run`] started it.
fn writer() -> Option<(usize, PathBuf)> {
    let w = std::env::var(WRITER).ok()?.parse().unwrap();
    Some((w, std::env::var_os(HOME).unwrap().into()))
}

#[test]
fn children_settings_of_every_process_are_kept() {
    if let Some((w, home)) = writer() {
        let s = spaces(&home);
        for n in 0..EACH {
            s.set_children(&space(w, n), true).unwrap();
        }
        return;
    }
    let home = tempfile::tempdir().unwrap();
    run("children_settings_of_every_process_are_kept", home.path());
    assert_eq!(
        spaces(home.path()).children_enabled().len(),
        PROCESSES * EACH
    );
}

#[test]
fn lifetimes_cleared_by_every_process_stay_cleared() {
    if let Some((w, home)) = writer() {
        let s = spaces(&home);
        for n in 0..EACH {
            s.clear_lifetime(&space(w, n)).unwrap();
        }
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let all: serde_json::Map<String, serde_json::Value> = (0..PROCESSES)
        .flat_map(|w| (0..EACH).map(move |n| space(w, n)))
        .map(|id| {
            let l = serde_json::json!({"expires_at_unix": 4_000_000_000u64, "on_expire": "delete"});
            (id, l)
        })
        .collect();
    let file = home.path().join("space-lifetimes.json");
    std::fs::write(&file, serde_json::to_vec(&all).unwrap()).unwrap();
    run(
        "lifetimes_cleared_by_every_process_stay_cleared",
        home.path(),
    );
    let left: serde_json::Map<String, serde_json::Value> =
        serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    assert!(left.is_empty(), "{} came back", left.len());
}

#[tokio::test]
async fn a_damaged_file_is_not_replaced() {
    let server = McpTestServer::start("").await.unwrap();
    let home = tempfile::tempdir().unwrap();
    let s = spaces(home.path());
    let id = s
        .add(&format!("{}/mcp", server.url), None, Some("one".into()))
        .await
        .unwrap()
        .id;
    // Every other Space's record is still in there for a person to repair.
    let damaged = r#"{"spaces": {"direct:other": 7}, "direct:other": {"expires"#;
    let children = home.path().join("spawn/enabled.json");
    let lifetimes = home.path().join("space-lifetimes.json");
    std::fs::create_dir_all(children.parent().unwrap()).unwrap();
    std::fs::write(&children, damaged).unwrap();
    std::fs::write(&lifetimes, damaged).unwrap();

    let e = s.set_children(&id, true).unwrap_err().to_string();
    assert!(e.contains("enabled.json"), "{e}");
    s.forget_children_of_gone(&Default::default());
    let e = s
        .set_lifetime(&id, Duration::from_secs(600), None)
        .unwrap_err()
        .to_string();
    assert!(e.contains("space-lifetimes.json"), "{e}");
    assert_eq!(std::fs::read_to_string(&children).unwrap(), damaged);
    assert_eq!(std::fs::read_to_string(&lifetimes).unwrap(), damaged);
}
