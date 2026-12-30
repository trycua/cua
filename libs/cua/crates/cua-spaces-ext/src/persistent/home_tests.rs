// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::*;

#[test]
fn guest_manifest_handles_native_tools_spaces_and_credential_exclusions() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("a user's home with spaces");
    let files = [
        ("%z", b"probe".as_slice()),
        ("hermes/memories/hello world.md", b"remember me".as_slice()),
        ("work/a file.txt", b"abc".as_slice()),
        ("hermes/state.db", b"durable state".as_slice()),
        ("hermes/.env", b"secret".as_slice()),
        ("hermes/auth.json", b"secret".as_slice()),
        ("hermes/.credentials.json", b"secret".as_slice()),
        ("hermes/credentials/provider", b"secret".as_slice()),
        ("hermes/vault/token", b"secret".as_slice()),
        ("hermes/cache/noise", b"cache".as_slice()),
    ];
    for (rel, bytes) in files {
        let path = dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }
    check_manifest(&dir, &mut std::process::Command::new("sh"));
    // Exercise the real macOS fallback even on machines with sha256sum
    // elsewhere on PATH. This is only a test-local directory of native tools.
    #[cfg(target_os = "macos")]
    {
        let bin = root.path().join("native-tools");
        std::fs::create_dir(&bin).unwrap();
        for tool in ["find", "stat", "shasum"] {
            std::os::unix::fs::symlink(format!("/usr/bin/{tool}"), bin.join(tool)).unwrap();
        }
        let mut command = std::process::Command::new("/bin/sh");
        command.env("PATH", bin);
        check_manifest(&dir, &mut command);
    }
}

fn check_manifest(dir: &std::path::Path, command: &mut std::process::Command) {
    let output = command
        .args(["-c", &manifest_script(dir.to_str().unwrap())])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let manifest = parse_manifest(&output.stdout).unwrap();
    assert_eq!(
        manifest.keys().map(String::as_str).collect::<Vec<_>>(),
        [
            "%z",
            "hermes/memories/hello world.md",
            "hermes/state.db",
            "work/a file.txt",
        ]
    );
    assert_eq!(
        manifest["work/a file.txt"],
        FileState {
            size: 3,
            sha256: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad".into(),
        }
    );
    assert_eq!(manifest["hermes/memories/hello world.md"].size, 11);
    assert_eq!(manifest["hermes/state.db"].size, 13);
}

#[test]
fn an_empty_home_lists_nothing_and_a_missing_one_is_an_error() {
    let root = tempfile::tempdir().unwrap();
    let list = |dir: &std::path::Path| {
        std::process::Command::new("sh")
            .args(["-c", &manifest_script(dir.to_str().unwrap())])
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap()
    };
    let empty = list(root.path());
    let stderr = String::from_utf8_lossy(&empty.stderr);
    assert!(empty.status.success(), "{stderr}");
    assert!(parse_manifest(&empty.stdout).unwrap().is_empty());

    let missing = list(&root.path().join("missing home"));
    assert_eq!(missing.status.code(), Some(66));
    let stderr = String::from_utf8_lossy(&missing.stderr);
    assert!(stderr.contains("the home folder is missing"), "{stderr}");
    // Nor is output without its second listing read as an empty home.
    assert!(parse_manifest(&missing.stdout).is_err());
}

#[test]
fn a_restored_list_answers_only_for_its_own_run() {
    let dir = tempfile::tempdir().unwrap();
    let files: Held = [("a.md".to_string(), "00".to_string())].into();
    Restored::write(dir.path(), "ada", "one", "local:room", files.clone()).unwrap();
    let in_space = |space| Restored::in_space(dir.path(), "ada", space);
    assert_eq!(in_space("local:room"), Some(files.clone()));
    assert_eq!(in_space("local:other"), None);
    assert_eq!(Restored::files(dir.path(), "ada", "one"), files);
    assert!(Restored::files(dir.path(), "ada", "two").is_empty());
    assert!(Restored::files(dir.path(), "bob", "one").is_empty());
    Restored::forget(dir.path(), "ada").unwrap();
    assert!(Restored::files(dir.path(), "ada", "one").is_empty());
    Restored::forget(dir.path(), "ada").unwrap();
    assert_eq!(in_space("local:room"), None);
    // A list from before the hashes and the Space were kept still says what
    // a save may delete, and nothing about unsaved work.
    let old = r#"{"id":"one","files":["a.md"]}"#;
    std::fs::write(Restored::path(dir.path(), "ada"), old).unwrap();
    let names = Restored::files(dir.path(), "ada", "one");
    assert_eq!(names.keys().collect::<Vec<_>>(), ["a.md"]);
    assert_eq!(in_space("local:room"), None);
}

#[test]
fn a_listing_cut_short_is_an_error_never_a_shorter_home() {
    let root = tempfile::tempdir().unwrap();
    for f in ["a.md", "b.md", END] {
        std::fs::write(root.path().join(f), f).unwrap();
    }
    let out = std::process::Command::new("sh")
        .args(["-c", &manifest_script(root.path().to_str().unwrap())])
        .output()
        .unwrap()
        .stdout;
    // A file named like the end does not end the listing.
    assert_eq!(parse_manifest(&out).unwrap().len(), 3);
    for cut in 0..out.len() {
        let e = parse_manifest(&out[..cut]).unwrap_err();
        assert_eq!(
            e.tag(),
            Error::Transfer(String::new()).tag(),
            "cut at {cut}"
        );
        assert!(e.to_string().contains("incomplete"), "cut at {cut}: {e}");
    }
}

#[test]
fn a_listing_that_lost_output_is_an_error() {
    let out = |dropped_bytes| cua_spacesd_client::Output {
        stdout: b"ok".to_vec(),
        dropped_bytes,
        ..Default::default()
    };
    assert_eq!(whole_output(out(0)).unwrap(), b"ok");
    let e = whole_output(out(12)).unwrap_err().to_string();
    assert!(e.contains("12 bytes"), "{e}");
}

/// `tar -T` on `names`, as a save runs it.
fn archive(dir: &Path, names: &[String]) -> Vec<u8> {
    let list = dir.join(".cua-save-t.list");
    std::fs::write(&list, archive_list(names)).unwrap();
    let out = std::process::Command::new("tar")
        .current_dir(dir)
        .env("COPYFILE_DISABLE", "1")
        .args(["-cf", "-", "-T"])
        .arg(&list)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

#[test]
fn names_that_look_like_options_are_archived_as_files() {
    let root = tempfile::tempdir().unwrap();
    let names = [
        "--checkpoint-action=exec=touch pwned",
        "--checkpoint=1",
        "-C",
        "-flag",
        "plain.md",
    ]
    .map(String::from);
    for n in &names {
        std::fs::write(root.path().join(n), n).unwrap();
    }
    assert!(archive_list(&names).lines().all(|l| l.starts_with("./")));
    let files = unpack(&archive(root.path(), &names), &names).unwrap();
    assert_eq!(files.len(), names.len());
    for n in &names {
        assert_eq!(files[n], n.as_bytes());
    }
    assert!(!root.path().join("pwned").exists());
}

#[test]
fn a_file_with_two_names_is_archived_under_both() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("a.md"), "same").unwrap();
    std::fs::hard_link(root.path().join("a.md"), root.path().join("b.md")).unwrap();
    let names = ["a.md", "b.md"].map(String::from);
    let files = unpack(&archive(root.path(), &names), &names).unwrap();
    assert_eq!(
        (&files["a.md"][..], &files["b.md"][..]),
        (&b"same"[..], &b"same"[..])
    );
}

#[test]
fn an_archive_cut_at_any_block_is_an_error() {
    let mut ar = tar::Builder::new(Vec::new());
    let names = ["a.md", "b.md"].map(String::from);
    for n in &names {
        let mut h = tar::Header::new_gnu();
        h.set_size(700);
        h.set_mode(0o600);
        ar.append_data(&mut h, n, [7u8; 700].as_slice()).unwrap();
    }
    let whole = ar.into_inner().unwrap();
    // Each file: a header and two blocks.
    assert_eq!(unpack(&whole[..512 * 6], &names).unwrap().len(), 2);
    for blocks in 0..6 {
        let e = unpack(&whole[..512 * blocks], &names).unwrap_err();
        assert_eq!(
            e.tag(),
            Error::Transfer(String::new()).tag(),
            "{blocks}: {e}"
        );
    }
}

#[test]
fn a_listing_line_cut_inside_a_character_is_skipped() {
    let hash = "a".repeat(64);
    // Byte 64 of the first line is the second byte of its last letter.
    let listing = format!(
        "3\ta.md\n{RS}{}\u{e9}  x.md\n{hash}  a.md\n\n{END}\n",
        "a".repeat(63)
    );
    let manifest = parse_manifest(listing.as_bytes()).unwrap();
    assert_eq!(manifest.keys().collect::<Vec<_>>(), ["a.md"]);
}

#[test]
fn links_in_an_archive_count_as_the_copies_they_stand_for() {
    let mut ar = tar::Builder::new(Vec::new());
    let names: Vec<String> = (0..10).map(|i| format!("{i}.md")).collect();
    for n in &names {
        let mut h = tar::Header::new_gnu();
        h.set_mode(0o600);
        if n == "0.md" {
            h.set_size(700);
            ar.append_data(&mut h, n, [7u8; 700].as_slice()).unwrap();
        } else {
            h.set_size(0);
            h.set_entry_type(tar::EntryType::Link);
            ar.append_link(&mut h, n, "0.md").unwrap();
        }
    }
    let tarball = ar.into_inner().unwrap();
    assert_eq!(unpack_within(&tarball, &names, 7000).unwrap().len(), 10);
    let e = unpack_within(&tarball, &names, 6999).unwrap_err();
    assert!(e.to_string().contains("over 6999 bytes"), "{e}");
}

#[tokio::test]
async fn an_archive_larger_than_expected_is_refused() {
    use cua_spacesd_client::testing::{MockAuth, MockServer};
    let srv = MockServer::start(MockAuth::default()).await;
    let home = tempfile::tempdir().unwrap();
    let spaces = cua_spaces::Spaces::builder().home(home.path()).build();
    let info = spaces
        .add(&format!("http://{}", srv.addr), None, Some("room".into()))
        .await
        .unwrap();
    let space = spaces.space(&info.id).await.unwrap();
    let guest = space.spacesd().unwrap();
    srv.state.put_file("/home/cua/a.tar", vec![7; 100_000]);
    let get = |limit| download_archive(guest, "/home/cua/a.tar", limit);
    assert_eq!(get(100_000).await.unwrap().len(), 100_000);
    let e = get(99_999).await.unwrap_err();
    assert!(e.to_string().contains("over 99999 bytes"), "{e}");
}
