// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! An empty `CUA_DRIVER_RS_HOME` or `CUA_DRIVER_TELEMETRY_HOME` is no
//! override. Taken as a path it names the working directory, where the driver
//! would delete a folder that is not its own or save a setting that the next
//! command never reads.

use std::path::{Path, PathBuf};
use std::process::Command;

use tempfile::TempDir;

/// A user home and a project folder the commands run from.
struct Sandbox {
    user: TempDir,
    project: TempDir,
}

impl Sandbox {
    fn new() -> Self {
        Self {
            user: tempfile::tempdir().expect("user home"),
            project: tempfile::tempdir().expect("project folder"),
        }
    }

    fn driver_home(&self) -> PathBuf {
        self.user.path().join(".cua-driver")
    }

    /// Run the driver in `cwd` and return its stdout.
    fn run(&self, cwd: &Path, args: &[&str]) -> String {
        let mut command = Command::new(env!("CARGO_BIN_EXE_cua-driver"));
        command
            .args(args)
            .current_dir(cwd)
            .env("HOME", self.user.path())
            .env("USERPROFILE", self.user.path())
            .env("HERMES_HOME", self.user.path().join(".hermes"))
            .env("CUA_DRIVER_RS_HOME", "")
            .env("CUA_DRIVER_TELEMETRY_HOME", "")
            // Nothing listens here, so no command reaches the network.
            .env("ALL_PROXY", "http://127.0.0.1:1")
            .env("HTTPS_PROXY", "http://127.0.0.1:1");
        // Each would decide the telemetry setting before the saved one does.
        for name in [
            "DO_NOT_TRACK",
            "CUA_DRIVER_RS_TELEMETRY_ENABLED",
            "CUA_TELEMETRY_ENABLED",
            "CUA_TELEMETRY",
            "CUA_HOME",
            "NO_PROXY",
            "no_proxy",
        ] {
            command.env_remove(name);
        }
        let output = cua_driver_testkit::retry_executable_file_busy(|| command.output())
            .expect("run cua-driver");
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).expect("UTF-8 output")
    }
}

fn write_skill(dir: &Path, text: &str) {
    std::fs::create_dir_all(dir).expect("skill folder");
    std::fs::write(dir.join("SKILL.md"), text).expect("skill file");
}

#[test]
fn skills_uninstall_removes_the_installed_pack_and_not_the_projects_folder() {
    let sandbox = Sandbox::new();
    let installed = sandbox.driver_home().join("skills").join("cua-driver");
    write_skill(&installed, "# installed\n");
    let config = sandbox.driver_home().join("config.json");
    std::fs::write(config, r#"{"telemetry_enabled":false}"#).expect("telemetry setting");
    let skills = sandbox.project.path().join("skills");
    let own = ["cua-driver", "cua-driver-rs"].map(|name| skills.join(name));
    for dir in &own {
        write_skill(dir, "# mine\n");
    }

    let path = sandbox.run(sandbox.project.path(), &["skills", "path"]);
    assert_eq!(Path::new(path.trim()), installed);

    sandbox.run(sandbox.project.path(), &["skills", "uninstall", "--all"]);
    for dir in &own {
        let kept = std::fs::read_to_string(dir.join("SKILL.md"));
        assert_eq!(kept.ok().as_deref(), Some("# mine\n"), "{}", dir.display());
    }
    assert!(!installed.exists(), "the installed pack was left behind");
}

#[test]
fn a_telemetry_opt_out_holds_in_every_working_directory() {
    let sandbox = Sandbox::new();
    sandbox.run(sandbox.project.path(), &["telemetry", "disable"]);

    let stray: Vec<_> = std::fs::read_dir(sandbox.project.path())
        .expect("project folder")
        .map(|entry| entry.expect("entry").file_name())
        .collect();
    assert!(
        stray.is_empty(),
        "saved in the working directory: {stray:?}"
    );

    let status = sandbox.run(sandbox.user.path(), &["telemetry", "status", "--json"]);
    let status: serde_json::Value = serde_json::from_str(&status).expect("status JSON");
    assert_eq!(status["enabled"], false, "{status}");
    assert_eq!(status["source"], "persisted", "{status}");
}
