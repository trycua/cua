// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `mcp-config` prints commands to paste into a shell. A driver whose path has
//! a space or a quote in it, such as the one in `Cua Spaces.app`, has to reach
//! the agent's CLI as one argument, or the agent saves a command that cannot
//! start.
#![cfg(unix)]

use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::PathBuf;
use std::process::Command;

struct Machine {
    _root: tempfile::TempDir,
    home: PathBuf,
    driver: PathBuf,
}

impl Machine {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let folder = root.path().join("o'neil/Cua Spaces.app/$x");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&folder).unwrap();
        let driver = folder.join("cua-driver");
        symlink(env!("CARGO_BIN_EXE_cua-driver"), &driver).unwrap();
        for agent in ["claude", "codex", "openclaw", "qwen"] {
            let cli = home.join(agent);
            std::fs::write(&cli, "#!/bin/sh\nprintf '%s\\n' \"$@\"\n").unwrap();
            std::fs::set_permissions(&cli, PermissionsExt::from_mode(0o755)).unwrap();
        }
        Machine {
            _root: root,
            home,
            driver,
        }
    }

    fn path(&self) -> &str {
        self.driver.to_str().unwrap()
    }

    fn run(&self, mut command: Command) -> String {
        command
            .env("HOME", &self.home)
            .env("PATH", &self.home)
            .env("CUA_DRIVER_RS_HOME", self.home.join(".cua-driver"))
            .env("CUA_DRIVER_RS_TELEMETRY_ENABLED", "0");
        let output = cua_driver_testkit::retry_executable_file_busy(|| command.output()).unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    }

    fn setup(&self, client: &str) -> String {
        let mut command = Command::new(&self.driver);
        command.args(["mcp-config", "--client", client, "--no-skills"]);
        self.run(command)
    }

    /// Paste `text` into a shell.
    fn paste(&self, text: &str) -> String {
        let mut shell = Command::new("/bin/sh");
        shell.args(["-c", text]);
        self.run(shell)
    }

    /// The arguments the agent's CLI gets from the printed command.
    fn received(&self, client: &str) -> Vec<String> {
        let received = self.paste(&self.setup(client));
        received.lines().map(str::to_owned).collect()
    }
}

#[test]
fn a_pasted_setup_command_hands_the_agent_the_whole_path() {
    let machine = Machine::new();
    let path = machine.path();
    assert_eq!(
        machine.received("codex"),
        ["mcp", "add", "cua-driver", "--", path, "mcp"]
    );
    assert_eq!(
        machine.received("qwen"),
        ["mcp", "add", "cua-driver", path, "mcp"]
    );
    for client in ["claude", "openclaw"] {
        let received = machine.received(client);
        let server: serde_json::Value = serde_json::from_str(received.last().unwrap()).unwrap();
        assert_eq!(server["command"], path, "{client}");
        assert_eq!(server["args"], serde_json::json!(["mcp"]), "{client}");
    }
}

#[test]
fn a_pasted_driver_command_runs_the_driver() {
    let machine = Machine::new();
    for (client, argument) in [("pi", "--help"), ("prime-agent", "skills status")] {
        let setup = machine.setup(client);
        let line = setup.lines().find(|line| line.contains(argument)).unwrap();
        assert!(!machine.paste(line.trim()).is_empty(), "{line}");
    }
}
