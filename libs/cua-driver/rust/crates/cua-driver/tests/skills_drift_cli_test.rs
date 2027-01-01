// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `cua-driver skills install|update|status` and `doctor` tell a link to the
//! skill pack from a stale plain copy of it, and `--replace-copies` turns only
//! real copies into links. Every run uses a throwaway home and no network.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use tempfile::TempDir;

const DRIVER: &str = env!("CARGO_PKG_VERSION");

struct Sandbox {
    _root: TempDir,
    home: PathBuf,
    driver_home: PathBuf,
}

impl Sandbox {
    /// A home whose local skill pack is at `version`.
    fn with_pack(version: &str) -> Self {
        let sandbox = Self::empty();
        write_pack(&sandbox.pack(), version);
        sandbox
    }

    fn empty() -> Self {
        let root = tempfile::tempdir().unwrap();
        // Resolved, so paths in output match on macOS, where /var is a link.
        let base = root.path().canonicalize().unwrap();
        let home = base.join("home");
        fs::create_dir_all(&home).unwrap();
        Sandbox {
            driver_home: base.join("driver"),
            home,
            _root: root,
        }
    }

    fn pack(&self) -> PathBuf {
        self.driver_home.join("skills/cua-driver")
    }

    /// Claude Code's skill path, with its skills folder present.
    fn claude(&self) -> PathBuf {
        let skills = self.home.join(".claude/skills");
        fs::create_dir_all(&skills).unwrap();
        skills.join("cua-driver")
    }

    fn run(&self, args: &[&str]) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_cua-driver"));
        cmd.args(args)
            .stdin(Stdio::null())
            .env("HOME", &self.home)
            .env("CUA_DRIVER_RS_HOME", &self.driver_home)
            .env("HERMES_HOME", self.home.join(".hermes"))
            .env("CUA_DRIVER_RS_TELEMETRY_ENABLED", "0")
            // Nothing listens here, so every download fails at once.
            .env("ALL_PROXY", "http://127.0.0.1:1")
            .env("HTTPS_PROXY", "http://127.0.0.1:1")
            .env_remove("NO_PROXY")
            .env_remove("no_proxy");
        cua_driver_testkit::retry_executable_file_busy(|| cmd.output()).expect("run driver")
    }

    fn doctor(&self) -> serde_json::Value {
        let output = self.run(&["doctor", "--json"]);
        serde_json::from_slice(&output.stdout).unwrap_or_else(|e| panic!("{e}: {output:?}"))
    }

    fn backups(&self) -> Vec<PathBuf> {
        fs::read_dir(self.driver_home.join("skill-backups"))
            .map(|dir| dir.map(|entry| entry.unwrap().path()).collect())
            .unwrap_or_default()
    }
}

fn write_pack(dir: &Path, version: &str) {
    fs::create_dir_all(dir).unwrap();
    fs::write(
        dir.join("SKILL.md"),
        format!(
            "---\nname: cua-driver\ndescription: Drive apps.\nmetadata:\n  version: {version} # x\n---\n# Skill {version}\n"
        ),
    )
    .unwrap();
    fs::write(dir.join("README.md"), "readme").unwrap();
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn is_link(path: &Path) -> bool {
    path.symlink_metadata().unwrap().file_type().is_symlink()
}

fn probe<'a>(report: &'a serde_json::Value, label: &str) -> Option<&'a serde_json::Value> {
    report["probes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|probe| probe["label"] == label)
}

#[test]
fn a_plain_copy_is_reported_with_its_drift_and_never_as_a_link() {
    let sandbox = Sandbox::with_pack("0.89.0");
    let copy = sandbox.claude();
    write_pack(&copy, "0.73.1");

    for args in [&["skills", "install"][..], &["skills", "status"]] {
        let output = sandbox.run(args);
        let text = text(&output);
        assert!(output.status.success(), "{text}");
        assert!(!text.contains("skill link already exists"), "{text}");
        assert!(text.contains("plain directory copy"), "{text}");
        assert!(text.contains("NOT receive updates"), "{text}");
        assert!(text.contains("0.73.1 -> 0.89.0"), "{text}");
        assert!(
            text.contains("cua-driver skills update --replace-copies"),
            "{text}"
        );
        assert!(!is_link(&copy), "reporting must not change the copy");
    }
}

#[test]
fn a_copy_shared_by_several_agents_is_reported_once_by_install() {
    let sandbox = Sandbox::with_pack("0.89.0");
    write_pack(&sandbox.home.join(".agents/skills/cua-driver"), "0.73.1");
    let text = text(&sandbox.run(&["skills", "install"]));
    assert_eq!(text.matches("plain directory copy").count(), 1, "{text}");
    assert!(text.contains("Codex, Pi, Cursor"), "{text}");
}

#[test]
fn versions_from_before_the_metadata_block_are_read() {
    let sandbox = Sandbox::with_pack("0.89.0");
    let copy = sandbox.claude();
    fs::create_dir_all(&copy).unwrap();
    fs::write(
        copy.join("SKILL.md"),
        "---\nname: cua-driver\nversion: 0.36.0 # x\ndescription: d\n---\n",
    )
    .unwrap();
    let text = text(&sandbox.run(&["skills", "install"]));
    assert!(text.contains("0.36.0 -> 0.89.0"), "{text}");
}

#[test]
fn a_link_to_the_pack_stays_quiet() {
    let sandbox = Sandbox::with_pack("0.89.0");
    symlink(sandbox.pack(), sandbox.claude()).unwrap();
    let output = sandbox.run(&["skills", "install"]);
    assert!(output.status.success());
    assert!(output.stderr.is_empty(), "{}", text(&output));
    assert!(text(&output).contains("skill link already exists"));
}

#[test]
fn a_custom_link_is_named_with_its_target_and_kept() {
    let sandbox = Sandbox::with_pack("0.89.0");
    let elsewhere = sandbox.home.join("checkout");
    write_pack(&elsewhere, "0.10.0");
    let gone = sandbox.home.join("unmounted/cua-driver");
    for target in [&elsewhere, &gone] {
        let link = sandbox.claude();
        symlink(target, &link).unwrap();
        for args in [
            &["skills", "install"][..],
            &["skills", "install", "--replace-copies"],
        ] {
            let output = sandbox.run(args);
            let text = text(&output);
            assert!(output.status.success(), "{text}");
            assert!(!text.contains("skill link already exists"), "{text}");
            assert!(text.contains("custom link"), "{text}");
            assert!(text.contains(&target.display().to_string()), "{text}");
            assert_eq!(&fs::read_link(&link).unwrap(), target);
        }
        fs::remove_file(&link).unwrap();
    }
}

#[test]
fn uninstall_keeps_links_it_did_not_make() {
    for args in [
        &["skills", "uninstall"][..],
        &["skills", "uninstall", "--all"],
    ] {
        let sandbox = Sandbox::with_pack("0.89.0");
        let elsewhere = sandbox.home.join("checkout");
        write_pack(&elsewhere, "0.10.0");
        // The pack of another Driver installation, and a folder that is gone.
        let other = sandbox.home.join(".cua-driver-local/skills/cua-driver");
        write_pack(&other, "0.50.0");
        let gone = sandbox.home.join("unmounted/cua-driver");
        for target in [&elsewhere, &other, &gone] {
            for name in ["cua-driver", "cua-driver-rs"] {
                let link = sandbox.claude().with_file_name(name);
                symlink(target, &link).unwrap();
                let output = sandbox.run(args);
                let text = text(&output);
                assert!(output.status.success(), "{text}");
                assert_eq!(fs::read_link(&link).ok().as_ref(), Some(target), "{text}");
                assert!(text.contains("custom link"), "{text}");
                assert!(text.contains(&target.display().to_string()), "{text}");
                fs::remove_file(&link).unwrap();
            }
        }
    }
}

#[test]
fn uninstall_removes_every_link_an_install_made() {
    let sandbox = Sandbox::with_pack("0.89.0");
    let live = sandbox.home.join(".cua-driver-rs/skills/cua-driver");
    write_pack(&live, "0.2.0");
    let targets = [
        sandbox.pack(),
        sandbox.pack().with_file_name("cua-driver-rs"),
        sandbox.home.join(".cua-driver-rs/skills/cua-driver-rs"),
        live,
    ];
    for target in &targets {
        for name in ["cua-driver", "cua-driver-rs"] {
            let link = sandbox.claude().with_file_name(name);
            symlink(target, &link).unwrap();
            let output = sandbox.run(&["skills", "uninstall"]);
            assert!(output.status.success(), "{}", text(&output));
            assert!(link.symlink_metadata().is_err(), "{}", text(&output));
        }
    }
}

#[test]
fn install_sweeps_only_its_own_links_under_the_old_name() {
    let sandbox = Sandbox::with_pack("0.89.0");
    let elsewhere = sandbox.home.join("checkout");
    write_pack(&elsewhere, "0.10.0");
    let link = sandbox.claude().with_file_name("cua-driver-rs");

    symlink(&elsewhere, &link).unwrap();
    let output = sandbox.run(&["skills", "install"]);
    assert!(output.status.success(), "{}", text(&output));
    assert_eq!(
        fs::read_link(&link).ok(),
        Some(elsewhere),
        "{}",
        text(&output)
    );

    fs::remove_file(&link).unwrap();
    symlink(sandbox.pack().with_file_name("cua-driver-rs"), &link).unwrap();
    let output = sandbox.run(&["skills", "install"]);
    assert!(output.status.success(), "{}", text(&output));
    assert!(link.symlink_metadata().is_err(), "{}", text(&output));
}

#[test]
fn a_dangling_link_to_the_old_pack_location_is_repaired() {
    let sandbox = Sandbox::with_pack("0.89.0");
    let link = sandbox.claude();
    symlink(
        sandbox.home.join(".cua-driver-rs/skills/cua-driver-rs"),
        &link,
    )
    .unwrap();
    assert!(sandbox.run(&["skills", "install"]).status.success());
    assert_eq!(fs::read_link(&link).unwrap(), sandbox.pack());
}

#[test]
fn replace_copies_links_the_copy_and_keeps_a_backup() {
    for flag in ["--replace-copies", "--migrate-copies"] {
        let sandbox = Sandbox::with_pack("0.89.0");
        let copy = sandbox.claude();
        write_pack(&copy, "0.73.1");
        fs::write(copy.join("WEB_APPS.md"), "shipped before 0.80").unwrap();

        let output = sandbox.run(&["skills", "install", flag]);
        assert!(output.status.success(), "{}", text(&output));
        assert_eq!(fs::read_link(&copy).unwrap(), sandbox.pack());
        let backups = sandbox.backups();
        assert_eq!(backups.len(), 1, "{backups:?}");
        assert!(fs::read_to_string(backups[0].join("SKILL.md"))
            .unwrap()
            .contains("0.73.1"));
        assert!(text(&output).contains(&backups[0].display().to_string()));

        let again = sandbox.run(&["skills", "install", flag]);
        assert!(again.status.success());
        assert_eq!(sandbox.backups().len(), 1);
    }
}

#[test]
fn replace_copies_refuses_a_copy_with_other_content() {
    type Prepare = fn(&Path);
    let cases: [(Prepare, &str); 3] = [
        (
            |copy| fs::write(copy.join("NOTES.md"), "mine").unwrap(),
            "NOTES.md",
        ),
        (
            |copy| fs::create_dir(copy.join("examples")).unwrap(),
            "examples",
        ),
        (
            |copy| {
                fs::remove_file(copy.join("README.md")).unwrap();
                symlink("/etc/hosts", copy.join("README.md")).unwrap();
            },
            "README.md",
        ),
    ];
    for (prepare, named) in cases {
        let sandbox = Sandbox::with_pack("0.89.0");
        let copy = sandbox.claude();
        write_pack(&copy, "0.73.1");
        prepare(&copy);
        let output = sandbox.run(&["skills", "install", "--replace-copies"]);
        let text = text(&output);
        assert_eq!(output.status.code(), Some(1), "{text}");
        assert!(text.contains("did not replace"), "{text}");
        assert!(text.contains(named), "{text}");
        assert!(copy.is_dir() && !is_link(&copy));
        assert!(copy.join(named).symlink_metadata().is_ok());
        assert!(sandbox.backups().is_empty());
    }
}

#[test]
fn replace_copies_leaves_an_unrelated_folder_or_file_alone() {
    let sandbox = Sandbox::with_pack("0.89.0");
    let path = sandbox.claude();
    fs::create_dir(&path).unwrap();
    fs::write(
        path.join("SKILL.md"),
        "---\nname: my-skill\ndescription: d\n---\n",
    )
    .unwrap();
    let output = text(&sandbox.run(&["skills", "install", "--replace-copies"]));
    assert!(output.contains("not a cua-driver skill"), "{output}");
    assert!(!output.contains("skill link already exists"), "{output}");
    assert!(path.join("SKILL.md").is_file() && !is_link(&path));

    fs::remove_dir_all(&path).unwrap();
    fs::write(&path, "a file").unwrap();
    let output = text(&sandbox.run(&["skills", "install", "--replace-copies"]));
    assert!(output.contains("is a file"), "{output}");
    assert_eq!(fs::read_to_string(&path).unwrap(), "a file");
}

#[test]
fn replace_copies_does_not_act_through_a_linked_skills_folder() {
    let sandbox = Sandbox::with_pack("0.89.0");
    let dotfiles = sandbox.home.join("dotfiles/skills");
    write_pack(&dotfiles.join("cua-driver"), "0.73.1");
    fs::create_dir_all(sandbox.home.join(".claude")).unwrap();
    symlink(&dotfiles, sandbox.home.join(".claude/skills")).unwrap();

    let output = sandbox.run(&["skills", "install", "--replace-copies"]);
    assert_eq!(output.status.code(), Some(1), "{}", text(&output));
    assert!(text(&output).contains("is itself a link"));
    assert!(!is_link(&dotfiles.join("cua-driver")));
}

#[test]
fn a_skills_folder_linked_into_the_driver_home_is_the_pack_not_a_copy() {
    let sandbox = Sandbox::with_pack("0.89.0");
    fs::create_dir_all(sandbox.home.join(".claude")).unwrap();
    symlink(
        sandbox.driver_home.join("skills"),
        sandbox.home.join(".claude/skills"),
    )
    .unwrap();
    let output = sandbox.run(&["skills", "install", "--replace-copies"]);
    assert!(output.status.success(), "{}", text(&output));
    assert!(sandbox.pack().join("SKILL.md").is_file());
    assert!(!is_link(&sandbox.pack()));
}

#[test]
fn a_failed_update_keeps_the_installed_pack() {
    let sandbox = Sandbox::with_pack("0.59.5");
    let output = sandbox.run(&["skills", "update"]);
    assert_eq!(output.status.code(), Some(1), "{}", text(&output));
    assert!(fs::read_to_string(sandbox.pack().join("SKILL.md"))
        .expect("the old pack must survive a failed download")
        .contains("0.59.5"));
    let left = fs::read_dir(sandbox.driver_home.join("skills"))
        .unwrap()
        .count();
    assert_eq!(left, 1, "no staging folder may stay behind");
}

#[test]
fn update_leaves_a_developers_linked_pack_alone() {
    let sandbox = Sandbox::empty();
    let checkout = sandbox.home.join("checkout");
    write_pack(&checkout, "0.1.0");
    fs::create_dir_all(sandbox.driver_home.join("skills")).unwrap();
    symlink(&checkout, sandbox.pack()).unwrap();
    let output = sandbox.run(&["skills", "update"]);
    assert!(output.status.success(), "{}", text(&output));
    assert_eq!(fs::read_link(sandbox.pack()).unwrap(), checkout);

    let report = sandbox.doctor();
    let detail = probe(&report, "skill pack").unwrap()["detail"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(detail.contains("Update that folder"), "{detail}");
}

#[test]
fn doctor_warns_about_an_outdated_pack_and_stale_copies() {
    let sandbox = Sandbox::with_pack("0.59.5");
    write_pack(&sandbox.claude(), "0.73.1");
    let report = sandbox.doctor();

    let pack = probe(&report, "skill pack").expect("skill pack probe");
    assert_eq!(pack["status"], "warn");
    assert_eq!(pack["data"]["version"], "0.59.5");
    assert_eq!(pack["data"]["driver_version"], DRIVER);
    assert_eq!(pack["data"]["up_to_date"], false);
    assert!(pack["detail"]
        .as_str()
        .unwrap()
        .contains("cua-driver skills update"));

    let agents = probe(&report, "agent skills").expect("agent skills probe");
    assert_eq!(agents["status"], "warn");
    let copies = agents["data"]["stale_copies"].as_array().unwrap();
    assert_eq!(copies.len(), 1);
    assert_eq!(copies[0]["version"], "0.73.1");
    assert_eq!(copies[0]["agents"][0], "Claude Code");
    let detail = agents["detail"].as_str().unwrap();
    assert!(detail.contains("--replace-copies"), "{detail}");
    assert!(detail.contains(&format!("0.73.1 -> {DRIVER}")), "{detail}");
}

#[test]
fn doctor_accepts_a_current_pack_and_linked_agents() {
    let sandbox = Sandbox::with_pack(DRIVER);
    symlink(sandbox.pack(), sandbox.claude()).unwrap();
    let report = sandbox.doctor();
    for label in ["skill pack", "agent skills"] {
        assert_eq!(probe(&report, label).unwrap()["status"], "ok", "{report}");
    }
}

#[test]
fn doctor_says_nothing_without_a_skill_pack() {
    let sandbox = Sandbox::empty();
    write_pack(&sandbox.claude(), "0.73.1");
    let report = sandbox.doctor();
    for label in ["skill pack", "agent skills"] {
        assert!(probe(&report, label).is_none(), "{report}");
    }
}
