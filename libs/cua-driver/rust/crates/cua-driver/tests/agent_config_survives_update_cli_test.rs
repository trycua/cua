// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The Linux installer keeps each version in `packages/releases/<version>`,
//! points the `packages/current` link at the active one and deletes old
//! versions. A command saved in an agent's config has to follow that link, or
//! the agent keeps the old driver after an update and then loses it.
#![cfg(unix)]

use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;

struct Install {
    _root: tempfile::TempDir,
    home: PathBuf,
    packages: PathBuf,
}

impl Install {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let packages = home.join(".cua-driver/packages");
        std::fs::create_dir_all(home.join(".cursor")).unwrap();
        let install = Install {
            _root: root,
            home,
            packages,
        };
        install.add_release("1.0.0");
        symlink("releases/1.0.0", install.packages.join("current")).unwrap();
        install
    }

    fn release(&self, version: &str) -> PathBuf {
        self.packages.join("releases").join(version)
    }

    fn add_release(&self, version: &str) {
        let built = Path::new(env!("CARGO_BIN_EXE_cua-driver"));
        let installed = self.release(version).join("cua-driver");
        std::fs::create_dir_all(self.release(version)).unwrap();
        if std::fs::hard_link(built, &installed).is_err() {
            std::fs::copy(built, &installed).unwrap();
        }
    }

    /// Run a release by its own path, which is what Linux reports for a
    /// driver started through any link.
    fn run(&self, version: &str, args: &[&str]) -> String {
        let mut command = Command::new(self.release(version).join("cua-driver"));
        command
            .args(args)
            .env("HOME", &self.home)
            .env("PATH", &self.home)
            .env("CUA_DRIVER_RS_HOME", self.home.join(".cua-driver"))
            .env("CUA_DRIVER_RS_TELEMETRY_ENABLED", "0");
        let output = cua_driver_testkit::retry_executable_file_busy(|| command.output()).unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    }

    fn current(&self) -> String {
        let current = self.packages.join("current/cua-driver");
        current.to_str().unwrap().to_owned()
    }
}

#[test]
fn a_connected_agent_launches_the_new_driver_after_an_update() {
    let install = Install::new();
    install.run("1.0.0", &["connect", "--client", "cursor"]);
    let config = std::fs::read_to_string(install.home.join(".cursor/mcp.json")).unwrap();
    let config: serde_json::Value = serde_json::from_str(&config).unwrap();
    let command = config["mcpServers"]["cua-driver"]["command"]
        .as_str()
        .unwrap();

    // Update to the next version, then delete the old one.
    install.add_release("2.0.0");
    std::fs::remove_file(install.packages.join("current")).unwrap();
    symlink("releases/2.0.0", install.packages.join("current")).unwrap();
    std::fs::remove_dir_all(install.release("1.0.0")).unwrap();

    let launched = std::fs::canonicalize(command)
        .unwrap_or_else(|error| panic!("the agent cannot start {command}: {error}"));
    let updated = install.release("2.0.0").join("cua-driver");
    assert_eq!(launched, updated.canonicalize().unwrap());
}

#[test]
fn printed_setups_name_the_path_that_updates_move() {
    let install = Install::new();
    let codex = install.run("1.0.0", &["mcp-config", "--client", "codex", "--no-skills"]);
    assert_eq!(
        codex.trim(),
        format!("codex mcp add cua-driver -- {} mcp", install.current())
    );
    let manifest: serde_json::Value =
        serde_json::from_str(&install.run("1.0.0", &["manifest"])).unwrap();
    assert_eq!(manifest["mcp_invocation"]["command"], install.current());
}

/// A kept older release that someone runs by its path is not the active one,
/// so the setup names the release that was asked for.
#[test]
fn an_inactive_release_keeps_its_own_path() {
    let install = Install::new();
    install.add_release("0.9.0");
    let codex = install.run("0.9.0", &["mcp-config", "--client", "codex", "--no-skills"]);
    let own = install.release("0.9.0").join("cua-driver");
    assert_eq!(
        codex.trim(),
        format!("codex mcp add cua-driver -- {} mcp", own.display())
    );
}
