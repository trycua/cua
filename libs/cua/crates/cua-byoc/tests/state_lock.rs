// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Several processes (the daemon, the CLI) change one `cloud/state.json` at
//! once: every record of each survives. The writers are real processes,
//! this test binary run again.

use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use cua_byoc::Store;
use cua_byoc::model::Resource;

const HOME: &str = "CUA_TEST_STATE_LOCK_HOME";
const WRITER: &str = "CUA_TEST_STATE_LOCK_WRITER";
const WRITERS: usize = 3;
const RECORDS: usize = 60;

/// The body of one writer process; nothing in a normal run.
#[test]
fn writer_process() {
    let (Some(home), Ok(writer)) = (std::env::var_os(HOME), std::env::var(WRITER)) else {
        return;
    };
    let home = Path::new(&home);
    let store = Store::new(home);
    std::fs::write(home.join(format!("ready-{writer}")), "").unwrap();
    wait_for(&home.join("go"));
    for n in 0..RECORDS {
        // What a create does: recorded as pending, then finished.
        let pending = Resource {
            provider: "aws".into(),
            resource_type: "instance".into(),
            name: format!("cua-{writer}-{n}"),
            state: "pending".into(),
            ..Default::default()
        };
        store.record(pending.clone()).unwrap();
        let made = Resource {
            id: format!("i-{writer}-{n}"),
            state: "running".into(),
            ..pending.clone()
        };
        store.commit(&pending, vec![made]).unwrap();
    }
}

fn wait_for(path: &Path) {
    let end = Instant::now() + Duration::from_secs(60);
    while !path.exists() {
        assert!(Instant::now() < end, "{} never came", path.display());
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn records_of_concurrent_processes_all_survive() {
    let dir = tempfile::tempdir().unwrap();
    let children: Vec<Child> = (0..WRITERS)
        .map(|w| {
            Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "writer_process", "--nocapture"])
                .env(HOME, dir.path())
                .env(WRITER, w.to_string())
                .stdout(Stdio::null())
                .spawn()
                .unwrap()
        })
        .collect();
    for w in 0..WRITERS {
        wait_for(&dir.path().join(format!("ready-{w}")));
    }
    std::fs::write(dir.path().join("go"), "").unwrap();
    // This process reads meanwhile: always a whole state, never an error.
    let reader = Store::new(dir.path());
    let mut seen = 0;
    for mut c in children {
        loop {
            let n = reader.resources().unwrap().len();
            assert!(n >= seen, "records went from {seen} to {n}");
            seen = n;
            if let Some(status) = c.try_wait().unwrap() {
                assert!(status.success(), "{status}");
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    let mut ids: Vec<String> = reader
        .resources()
        .unwrap()
        .into_iter()
        .map(|r| r.id)
        .collect();
    ids.sort();
    let mut want: Vec<String> = (0..WRITERS)
        .flat_map(|w| (0..RECORDS).map(move |n| format!("i-{w}-{n}")))
        .collect();
    want.sort();
    assert_eq!(ids, want);
    assert!(
        reader.path().with_file_name("state.lock").exists(),
        "the lock file stays"
    );
}
