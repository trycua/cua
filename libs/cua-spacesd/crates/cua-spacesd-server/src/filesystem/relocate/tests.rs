// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::*;

use std::collections::BTreeMap;
use std::fs;

/// Every entry below a directory: relative path (with `/` on every platform)
/// to content (files), `/` (directories) or `-> target` (links).
fn tree(root: &Path) -> BTreeMap<String, String> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, String>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let meta = fs::symlink_metadata(&path).unwrap();
            let name = path.strip_prefix(root).unwrap().display().to_string();
            let name = name.replace(std::path::MAIN_SEPARATOR, "/");
            if meta.is_dir() {
                out.insert(name, "/".into());
                walk(root, &path, out);
            } else if meta.file_type().is_symlink() {
                let target = fs::read_link(&path).unwrap();
                out.insert(name, format!("-> {}", target.display()));
            } else if meta.is_file() {
                out.insert(name, fs::read_to_string(&path).unwrap());
            } else {
                out.insert(name, "special".into());
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

type Entries = &'static [(&'static str, &'static str)];

fn expect(root: &Path, entries: &[(&str, &str)]) {
    let want: BTreeMap<_, _> = entries
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
    assert_eq!(tree(root), want);
}

/// `a`, `f` (files), `d` and `e` (directories with content).
fn fixture() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let w = tmp.path();
    fs::write(w.join("a"), "a").unwrap();
    fs::write(w.join("f"), "f").unwrap();
    fs::create_dir_all(w.join("d/sub")).unwrap();
    fs::write(w.join("d/sub/x"), "x").unwrap();
    fs::create_dir(w.join("e")).unwrap();
    fs::write(w.join("e/old"), "old").unwrap();
    tmp
}

/// Makes `link` lead to the directory `target`.
#[cfg(unix)]
fn link_dir(target: &Path, link: &Path) {
    std::os::unix::fs::symlink(target, link).unwrap();
}

/// Makes `link` lead to the directory `target`: a junction, which unlike a
/// symbolic link needs no privilege.
#[cfg(windows)]
fn link_dir(target: &Path, link: &Path) {
    // `mklink` reads a `/` as the start of an option.
    let native = |path: &Path| path.display().to_string().replace('/', "\\");
    let output = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J", &native(link), &native(target)])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
}

fn replace(from: &Path, to: &Path) -> Result<(), MoveError> {
    move_entry(from, to, true, false)
}

fn assert_invalid(result: Result<(), MoveError>) {
    assert!(matches!(result, Err(MoveError::Invalid(_))), "{result:?}");
}

#[test]
fn the_same_path_is_left_alone() {
    let tmp = fixture();
    let w = tmp.path();
    let before = tree(w);
    replace(&w.join("a"), &w.join("a")).unwrap();
    replace(&w.join("d"), &w.join("d")).unwrap();
    assert!(matches!(
        move_entry(&w.join("a"), &w.join("a"), false, false),
        Err(MoveError::Exists)
    ));
    assert_eq!(tree(w), before);
}

#[test]
fn the_same_path_through_a_linked_parent_is_left_alone() {
    let tmp = fixture();
    let w = tmp.path();
    link_dir(&w.join("d"), &w.join("link"));
    let before = tree(w);
    replace(&w.join("d/sub/x"), &w.join("link/sub/x")).unwrap();
    replace(&w.join("link/sub"), &w.join("d/sub")).unwrap();
    assert_eq!(tree(w), before);
}

#[test]
fn a_case_only_rename_keeps_the_content() {
    let tmp = tempfile::tempdir().unwrap();
    let w = tmp.path();
    fs::write(w.join("Report.txt"), "report").unwrap();
    fs::create_dir(w.join("Dir")).unwrap();
    fs::write(w.join("Dir/x"), "x").unwrap();
    replace(&w.join("Report.txt"), &w.join("report.txt")).unwrap();
    replace(&w.join("Dir"), &w.join("dir")).unwrap();
    expect(w, &[("report.txt", "report"), ("dir", "/"), ("dir/x", "x")]);
}

#[test]
fn a_case_only_rename_of_a_file_with_other_links_keeps_the_content() {
    let tmp = tempfile::tempdir().unwrap();
    let w = tmp.path();
    fs::write(w.join("Report.txt"), "report").unwrap();
    fs::hard_link(w.join("Report.txt"), w.join("other")).unwrap();
    replace(&w.join("Report.txt"), &w.join("report.txt")).unwrap();
    expect(w, &[("report.txt", "report"), ("other", "report")]);
}

#[test]
fn a_hard_link_moved_over_another_leaves_one_name() {
    let tmp = fixture();
    let w = tmp.path();
    fs::hard_link(w.join("a"), w.join("b")).unwrap();
    fs::hard_link(w.join("a"), w.join("e/c")).unwrap();
    let names = || {
        ["a", "b", "e/c"]
            .into_iter()
            .filter(|n| w.join(n).exists())
            .collect::<Vec<_>>()
    };
    replace(&w.join("a"), &w.join("b")).unwrap();
    assert_eq!(names(), ["b", "e/c"]);
    replace(&w.join("b"), &w.join("e/c")).unwrap();
    assert_eq!(names(), ["e/c"]);
    assert_eq!(fs::read_to_string(w.join("e/c")).unwrap(), "a");
    assert_eq!(tree(w).len(), 7, "{:?}", tree(w));
}

#[test]
fn a_path_and_its_parent_are_refused_untouched() {
    let tmp = fixture();
    let w = tmp.path();
    let before = tree(w);
    // Into itself: existing, new, and with parents that would be created.
    assert_invalid(replace(&w.join("d"), &w.join("d/sub")));
    assert_invalid(replace(&w.join("d"), &w.join("d/sub/x")));
    assert_invalid(replace(&w.join("d"), &w.join("d/new")));
    assert_invalid(move_entry(&w.join("d"), &w.join("d/n1/n2/n3"), true, true));
    assert_invalid(move_entry(&w.join("d"), &w.join("d/new"), false, false));
    // Over its own parent.
    assert_invalid(replace(&w.join("d/sub"), &w.join("d")));
    assert_invalid(replace(&w.join("d/sub/x"), &w.join("d")));
    // A file has nothing below it.
    assert!(replace(&w.join("a"), &w.join("a/b")).is_err());
    assert_eq!(tree(w), before);
}

#[test]
fn a_path_and_its_parent_are_recognized_through_links() {
    let tmp = fixture();
    let w = tmp.path();
    link_dir(&w.join("d/sub"), &w.join("link"));
    let target = fs::read_link(w.join("link")).unwrap();
    let before = tree(w);
    assert_invalid(replace(&w.join("d"), &w.join("link/new")));
    assert_invalid(replace(&w.join("link/x"), &w.join("d")));
    assert_eq!(tree(w), before);
    // The link itself contains nothing: it can be moved and replaced.
    replace(&w.join("link"), &w.join("d/sub/link")).unwrap();
    assert_eq!(fs::read_link(w.join("d/sub/link")).unwrap(), target);
    link_dir(&w.join("d"), &w.join("parent"));
    replace(&w.join("d/sub/x"), &w.join("parent")).unwrap();
    assert_eq!(fs::read_to_string(w.join("parent")).unwrap(), "x");
    assert!(w.join("d/sub").is_dir());
}

#[test]
fn the_root_is_refused() {
    let tmp = fixture();
    assert_invalid(replace(&tmp.path().join("a"), Path::new("/")));
    assert_invalid(replace(Path::new("/"), &tmp.path().join("a")));
}

/// Runs `replacement` for every combination of a file and a directory and
/// checks that only the new content is left.
fn check_replacements(replacement: fn(&Path, &Path)) {
    let cases: [(&str, &str, Entries); 4] = [
        (
            "a",
            "f",
            &[
                ("f", "a"),
                ("d", "/"),
                ("d/sub", "/"),
                ("d/sub/x", "x"),
                ("e", "/"),
                ("e/old", "old"),
            ],
        ),
        (
            "a",
            "e",
            &[
                ("f", "f"),
                ("d", "/"),
                ("d/sub", "/"),
                ("d/sub/x", "x"),
                ("e", "a"),
            ],
        ),
        (
            "d",
            "f",
            &[
                ("a", "a"),
                ("f", "/"),
                ("f/sub", "/"),
                ("f/sub/x", "x"),
                ("e", "/"),
                ("e/old", "old"),
            ],
        ),
        (
            "d",
            "e",
            &[
                ("a", "a"),
                ("f", "f"),
                ("e", "/"),
                ("e/sub", "/"),
                ("e/sub/x", "x"),
            ],
        ),
    ];
    for (from, to, want) in cases {
        let tmp = fixture();
        let w = tmp.path().canonicalize().unwrap();
        replacement(&w.join(from), &w.join(to));
        expect(&w, want);
    }
}

#[test]
fn overwrite_replaces_files_and_directories() {
    check_replacements(|from, to| replace(from, to).unwrap());
}

#[test]
fn the_backup_path_replaces_files_and_directories() {
    check_replacements(|from, to| replace_with_backup(from, to).unwrap());
}

#[test]
fn the_copy_path_replaces_files_and_directories() {
    check_replacements(|from, to| move_by_copy(from, to, true).unwrap());
}

/// Replaces `d` with `a` (a file over a directory) where the swap fails with
/// `error`, and returns the result.
fn replace_when_swap_fails(w: &Path, error: fn() -> Error) -> IoResult<()> {
    replace_entry(&w.join("a"), &w.join("d"), |_, _| Err(error()))
}

#[test]
fn a_swap_that_does_not_exist_here_goes_through_a_backup() {
    let errors: &[fn() -> Error] = &[
        || ErrorKind::Unsupported.into(),
        // On one device: an overlay lower-layer directory.
        || ErrorKind::CrossesDevices.into(),
        #[cfg(unix)]
        || Error::from_raw_os_error(libc::EINVAL),
        #[cfg(unix)]
        || Error::from_raw_os_error(libc::ENOSYS),
        #[cfg(unix)]
        || Error::from_raw_os_error(libc::ENOTSUP),
        #[cfg(unix)]
        || Error::from_raw_os_error(libc::EXDEV),
    ];
    for error in errors {
        let tmp = fixture();
        let w = tmp.path();
        replace_when_swap_fails(w, *error).unwrap();
        expect(w, &[("f", "f"), ("d", "a"), ("e", "/"), ("e/old", "old")]);
    }
}

/// The backup path would succeed in each case, so an untouched destination
/// shows that it was not taken.
#[cfg(unix)]
#[test]
fn any_other_swap_error_is_reported_with_both_paths_untouched() {
    use std::os::unix::fs::MetadataExt as _;
    let errors: &[fn() -> Error] = &[
        || Error::from_raw_os_error(libc::EACCES),
        || Error::from_raw_os_error(libc::EPERM),
        || Error::from_raw_os_error(libc::ENOENT),
        || Error::from_raw_os_error(libc::EROFS),
        || Error::from_raw_os_error(libc::EBUSY),
        || Error::from_raw_os_error(libc::ENOSPC),
        || Error::from_raw_os_error(libc::EIO),
    ];
    let tmp = fixture();
    let w = tmp.path();
    let state = || {
        let meta = |path: &Path| {
            let meta = fs::symlink_metadata(path).unwrap();
            (meta.ino(), meta.ctime(), meta.ctime_nsec())
        };
        // The change time of `w` too: a rename and back would show there.
        (tree(w), meta(w), meta(&w.join("a")), meta(&w.join("d")))
    };
    let before = state();
    for error in errors {
        let got = replace_when_swap_fails(w, *error).unwrap_err();
        assert_eq!(got.raw_os_error(), error().raw_os_error());
        assert_eq!(state(), before, "{got}");
    }
}

#[cfg(target_os = "macos")]
#[test]
fn directories_are_swapped_atomically() {
    let tmp = fixture();
    let w = tmp.path();
    exchange(&w.join("d"), &w.join("e")).unwrap();
    exchange(&w.join("a"), &w.join("e")).unwrap();
    assert_eq!(fs::read_to_string(w.join("a/sub/x")).unwrap(), "x");
    assert_eq!(fs::read_to_string(w.join("d/old")).unwrap(), "old");
    assert_eq!(fs::read_to_string(w.join("e")).unwrap(), "a");
}

#[test]
fn without_overwrite_nothing_is_replaced() {
    let tmp = fixture();
    let w = tmp.path();
    let before = tree(w);
    for (from, to) in [("a", "f"), ("a", "e"), ("d", "f"), ("d", "e")] {
        let (from, to) = (w.join(from), w.join(to));
        assert!(matches!(
            move_entry(&from, &to, false, false),
            Err(MoveError::Exists)
        ));
        // Also when the destination appears after the check.
        for result in [commit(&from, &to, false), move_by_copy(&from, &to, false)] {
            assert_eq!(result.unwrap_err().kind(), ErrorKind::AlreadyExists);
        }
        assert_eq!(tree(w), before);
    }
}

#[test]
fn a_new_destination_can_get_its_parents() {
    let tmp = fixture();
    let w = tmp.path();
    assert!(replace(&w.join("a"), &w.join("n/m/a")).is_err());
    assert!(!w.join("n").exists());
    move_entry(&w.join("a"), &w.join("n/m/a"), false, true).unwrap();
    assert_eq!(fs::read_to_string(w.join("n/m/a")).unwrap(), "a");
    assert!(!w.join("a").exists());
}

#[test]
fn a_missing_source_leaves_the_destination() {
    let tmp = fixture();
    let w = tmp.path();
    let before = tree(w);
    for to in ["f", "e", "n/m"] {
        match move_entry(&w.join("missing"), &w.join(to), true, true) {
            Err(MoveError::Io(e, path)) => {
                assert_eq!(e.kind(), ErrorKind::NotFound);
                assert_eq!(path, w.join("missing"));
            }
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(tree(w), before);
}

#[test]
fn a_failed_rename_restores_the_backup() {
    let tmp = fixture();
    let w = tmp.path();
    let before = tree(w);
    // The source vanished after the checks.
    for to in ["f", "e"] {
        let error = replace_with_backup(&w.join("missing"), &w.join(to)).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::NotFound);
        assert_eq!(tree(w), before);
    }
}

#[test]
fn putting_back_never_replaces_and_says_where_the_content_is() {
    let tmp = fixture();
    let w = tmp.path();
    let before = tree(w);
    let error = put_back(&w.join("a"), &w.join("f"), Error::other("first"));
    let message = error.to_string();
    assert!(message.contains("first"), "{message}");
    assert!(
        message.contains(&w.join("a").display().to_string()),
        "{message}"
    );
    assert_eq!(tree(w), before);
}

#[cfg(unix)]
mod unix {
    use super::*;
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

    fn chmod(path: &Path, mode: u32) {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    fn mode(path: &Path) -> u32 {
        fs::symlink_metadata(path).unwrap().mode() & 0o7777
    }

    /// Root ignores directory permissions.
    fn is_root() -> bool {
        // SAFETY: no preconditions.
        unsafe { libc::geteuid() == 0 }
    }

    #[test]
    fn a_directory_that_cannot_change_keeps_both_paths() {
        if is_root() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let w = tmp.path();
        for side in ["src", "dst"] {
            fs::create_dir_all(w.join(side).join("d")).unwrap();
            fs::write(w.join(side).join("d/x"), side).unwrap();
            fs::write(w.join(side).join("f"), side).unwrap();
        }
        let before = tree(w);
        for locked in ["src", "dst"] {
            chmod(&w.join(locked), 0o555);
            for from in ["src/f", "src/d"] {
                for to in ["dst/f", "dst/d"] {
                    let (from, to) = (w.join(from), w.join(to));
                    let moved = replace(&from, &to);
                    let copied = move_by_copy(&from, &to, true);
                    assert_eq!(tree(w), before, "{locked}: {from:?} {to:?}");
                    assert!(
                        matches!(&moved, Err(MoveError::Io(e, _)) if e.kind() == ErrorKind::PermissionDenied),
                        "{moved:?}"
                    );
                    assert_eq!(copied.unwrap_err().kind(), ErrorKind::PermissionDenied);
                }
            }
            chmod(&w.join(locked), 0o755);
        }
    }

    #[test]
    fn a_copy_that_fails_midway_keeps_both_paths() {
        let tmp = fixture();
        let w = tmp.path();
        let fifo = std::ffi::CString::new(w.join("d/pipe").to_str().unwrap()).unwrap();
        // SAFETY: a NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        let before = tree(w);
        for to in ["f", "e"] {
            let error = move_by_copy(&w.join("d"), &w.join(to), true).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::InvalidInput);
            assert_eq!(tree(w), before);
        }
        // Within one file system a FIFO is renamed like anything else.
        replace(&w.join("d"), &w.join("e")).unwrap();
        assert_eq!(tree(w)["e/pipe"], "special");
    }

    /// `copy_tree` looks first, so this is a path swapped after that.
    #[test]
    fn copying_a_file_refuses_a_link_and_a_fifo() {
        let tmp = fixture();
        let w = tmp.path();
        std::os::unix::fs::symlink("a", w.join("link")).unwrap();
        let fifo = std::ffi::CString::new(w.join("pipe").to_str().unwrap()).unwrap();
        // SAFETY: a NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        let before = tree(w);

        let error = copy_file(&w.join("link"), &w.join("copy")).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::ELOOP));
        // Nothing writes to the FIFO: a blocking open would hang here.
        let error = copy_file(&w.join("pipe"), &w.join("copy")).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidInput);
        let error = copy_file(&w.join("d"), &w.join("copy")).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidInput);
        assert_eq!(tree(w), before);
    }

    #[test]
    fn copying_a_file_never_writes_through_an_existing_path() {
        let tmp = fixture();
        let w = tmp.path();
        std::os::unix::fs::symlink("f", w.join("link")).unwrap();
        let before = tree(w);
        for to in ["f", "link"] {
            let error = copy_file(&w.join("a"), &w.join(to)).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::AlreadyExists);
        }
        assert_eq!(tree(w), before);
    }

    #[test]
    fn a_copy_that_keeps_its_owner_keeps_set_id_bits() {
        let tmp = fixture();
        let w = tmp.path();
        // The group is this process's own, which it may set.
        // SAFETY: no preconditions.
        let gid = unsafe { libc::getegid() };
        std::os::unix::fs::chown(w.join("a"), None, Some(gid)).unwrap();
        chmod(&w.join("a"), 0o4755);
        copy_file(&w.join("a"), &w.join("copy")).unwrap();
        assert_eq!(mode(&w.join("copy")), 0o4755);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_copy_keeps_user_attributes() {
        use crate::filesystem::xattr;
        use std::os::fd::AsRawFd as _;
        let tmp = fixture();
        let w = tmp.path();
        let values = std::collections::HashMap::from([
            ("owner".to_owned(), "someone".to_owned()),
            ("empty".to_owned(), String::new()),
        ]);
        let attributes = xattr::Attributes::from_request("user.test.", &values).unwrap();
        for path in ["d", "d/sub/x"] {
            let file = fs::File::open(w.join(path)).unwrap();
            if let Err(status) = xattr::set_on_fd(file.as_raw_fd(), &attributes) {
                assert_eq!(status.code(), tonic::Code::FailedPrecondition, "{status}");
                eprintln!("skipped: {}", status.message());
                return;
            }
        }
        // Read-only originals: the attributes are stored before the mode.
        chmod(&w.join("d/sub/x"), 0o440);
        chmod(&w.join("d"), 0o550);
        stage_copy(&w.join("d"), &w.join("copy")).unwrap();
        for path in ["copy", "copy/sub/x"] {
            assert_eq!(xattr::read(&w.join(path), "user.test.", false), values);
        }
        assert!(xattr::read(&w.join("copy/sub"), "user.test.", false).is_empty());
        chmod(&w.join("d"), 0o750);
        chmod(&w.join("copy"), 0o750);
    }

    #[test]
    fn a_copy_keeps_links_modes_and_times() {
        let tmp = fixture();
        let w = tmp.path();
        std::os::unix::fs::symlink("missing", w.join("d/link")).unwrap();
        let x = w.join("d/sub/x");
        let then = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
        fs::File::options()
            .write(true)
            .open(&x)
            .unwrap()
            .set_modified(then)
            .unwrap();
        chmod(&x, 0o440);
        chmod(&w.join("d"), 0o750);
        stage_copy(&w.join("d"), &w.join("copy")).unwrap();
        let copy = w.join("copy");
        assert_eq!(tree(&copy), tree(&w.join("d")));
        assert_eq!(mode(&copy), 0o750);
        assert_eq!(mode(&copy.join("sub/x")), 0o440);
        assert_eq!(
            fs::metadata(copy.join("sub/x"))
                .unwrap()
                .modified()
                .unwrap(),
            then
        );
    }

    #[test]
    fn a_copy_with_another_owner_loses_set_id_bits() {
        let tmp = fixture();
        let file = tmp.path().join("a");
        chmod(&file, 0o4755);
        let meta = fs::metadata(&file).unwrap();
        assert_eq!(permissions(&meta, true).mode() & 0o7777, 0o4755);
        assert_eq!(permissions(&meta, false).mode() & 0o7777, 0o755);
    }

    /// A directory on another file system: `CUA_TEST_OTHER_DEVICE`, or shared
    /// memory on Linux.
    fn other_device(than: &Path) -> Option<tempfile::TempDir> {
        let root = std::env::var_os("CUA_TEST_OTHER_DEVICE")
            .map_or_else(|| PathBuf::from("/dev/shm"), PathBuf::from);
        let dir = tempfile::tempdir_in(root).ok()?;
        let device = |path: &Path| fs::metadata(path).unwrap().dev();
        (device(dir.path()) != device(than)).then_some(dir)
    }

    #[test]
    fn moves_across_file_systems() {
        let Some(other) = other_device(fixture().path()) else {
            eprintln!("skipped: no second file system");
            return;
        };
        let o = other.path();
        let tmp = fixture();
        let w = tmp.path();
        replace(&w.join("a"), &o.join("new")).unwrap();
        replace(&w.join("d"), &o.join("dir")).unwrap();
        replace(&w.join("f"), &o.join("new")).unwrap();
        replace(&w.join("e"), &o.join("dir")).unwrap();
        expect(w, &[]);
        expect(o, &[("new", "f"), ("dir", "/"), ("dir/old", "old")]);
        // A file over a directory, and nothing replaced without `overwrite`.
        fs::write(w.join("g"), "g").unwrap();
        assert!(matches!(
            move_entry(&w.join("g"), &o.join("dir"), false, false),
            Err(MoveError::Exists)
        ));
        if !is_root() {
            chmod(w, 0o555);
            assert!(replace(&w.join("g"), &o.join("dir")).is_err());
            chmod(w, 0o755);
        }
        expect(w, &[("g", "g")]);
        expect(o, &[("new", "f"), ("dir", "/"), ("dir/old", "old")]);
        replace(&w.join("g"), &o.join("dir")).unwrap();
        expect(w, &[]);
        expect(o, &[("new", "f"), ("dir", "g")]);
    }
}
