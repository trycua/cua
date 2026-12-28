// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The agent homes of a mock Space, as a folder on this computer.

use std::path::{Path, PathBuf};

use cua_spacesd_client::testing::MockState;

/// The guest user's home folder.
pub const GUEST_HOME: &str = "/home/cua";

/// Runs the scripts that touch agent homes on `root`, which stands in for
/// [`GUEST_HOME`]. The archives and lists they exchange with the host go
/// through the mock's own files.
pub fn run_home_script(
    root: &Path,
    state: &MockState,
    line: &str,
) -> Option<(i32, Vec<u8>, Vec<u8>)> {
    if !line.contains("/cua-volume/agents/") {
        return None;
    }
    let real = |p: &str| PathBuf::from(p.replacen(GUEST_HOME, root.to_str().unwrap(), 1));
    for (path, data) in state.files() {
        // Only what this script reads: an older upload is long removed.
        if path.contains("/cua-volume/agents/") && path.contains("/.cua-") && line.contains(&path) {
            std::fs::create_dir_all(real(&path).parent().unwrap()).unwrap();
            std::fs::write(real(&path), data).unwrap();
        }
    }
    let out = std::process::Command::new("sh")
        .args(["-c", &line.replace(GUEST_HOME, root.to_str().unwrap())])
        .output()
        .unwrap();
    let homes = format!("{GUEST_HOME}/cua-volume/agents");
    for agent in std::fs::read_dir(real(&homes)).into_iter().flatten() {
        let agent = agent.unwrap().file_name().into_string().unwrap();
        let dir = format!("{homes}/{agent}");
        for e in std::fs::read_dir(real(&dir)).into_iter().flatten() {
            let name = e.unwrap().file_name().into_string().unwrap();
            if name.starts_with(".cua-save-") && name.ends_with(".tar") {
                let path = format!("{dir}/{name}");
                state.put_file(&path, std::fs::read(real(&path)).unwrap());
            }
        }
    }
    // The mock keeps its own record of the folders a start makes.
    if line.contains("mkdir") {
        return None;
    }
    Some((out.status.code().unwrap_or(-1), out.stdout, out.stderr))
}
