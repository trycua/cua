//! Where a guest's files may land on this host.
//!
//! A guest names its own files, and a name that is plain in the guest can be
//! a path on the host: `..\..\x.bat` is one Linux file name and three Windows
//! components. Every name is therefore judged by the rules of all hosts at
//! once, whatever this host or the guest runs.

use crate::error::Result;
use std::path::{Path, PathBuf};

/// Checks one guest file name as a single path component on any host.
/// Refused: an empty name, `.`, `..`, `/`, `\`, `:` (drives and NTFS
/// streams), control characters (NUL included), a trailing dot or space
/// (Windows drops them, so the name becomes another one) and Windows device
/// names, with or without an extension.
pub fn check_host_component(name: &str) -> std::result::Result<(), String> {
    let why = if name.is_empty() {
        "it is empty"
    } else if name == "." || name == ".." {
        "it is a relative directory"
    } else if name.contains(['/', '\\']) {
        "it contains a path separator"
    } else if name.contains(':') {
        "it contains a colon (a Windows drive or file stream)"
    } else if name.chars().any(char::is_control) {
        "it contains a control character"
    } else if name.ends_with(['.', ' ']) {
        "it ends with a dot or a space"
    } else if is_windows_device(name) {
        "it is a Windows device name"
    } else {
        return Ok(());
    };
    Err(format!(
        "file name {name:?} is not safe on this host: {why}"
    ))
}

/// Checks a `/`-separated relative path: every component passes
/// [`check_host_component`], so the path is not absolute and stays inside
/// the folder it is joined to.
pub fn check_host_relative_path(rel: &str) -> std::result::Result<(), String> {
    rel.split('/').try_for_each(check_host_component)
}

/// `CON`, `nul.txt`, `COM1 .log`: Windows opens the device whatever follows
/// the first dot.
fn is_windows_device(name: &str) -> bool {
    let base = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    if matches!(
        base.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) {
        return true;
    }
    let Some(port) = base
        .strip_prefix("COM")
        .or_else(|| base.strip_prefix("LPT"))
    else {
        return false;
    };
    // Windows also reads the superscript digits as port numbers.
    let mut port = port.chars();
    matches!(
        port.next(),
        Some('0'..='9' | '\u{b9}' | '\u{b2}' | '\u{b3}')
    ) && port.next().is_none()
}

fn refused(kind: std::io::ErrorKind, why: String) -> crate::Error {
    std::io::Error::new(kind, why).into()
}

/// Creates the folder `rel` (checked by [`check_host_relative_path`]; `""`
/// is `root`) under the existing folder `root` and returns its path. Folders
/// already there are reused; a symlink, junction or file in the way is an
/// error, so nothing below `root` leads outside it.
pub async fn create_host_dir_under(root: &Path, rel: &str) -> Result<PathBuf> {
    let mut dir = root.to_path_buf();
    if rel.is_empty() {
        return Ok(dir);
    }
    check_host_relative_path(rel).map_err(|e| refused(std::io::ErrorKind::InvalidInput, e))?;
    for name in rel.split('/') {
        dir.push(name);
        match tokio::fs::create_dir(&dir).await {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                if !tokio::fs::symlink_metadata(&dir).await?.is_dir() {
                    return Err(refused(
                        std::io::ErrorKind::AlreadyExists,
                        format!("{} exists and is not a folder", dir.display()),
                    ));
                }
            }
            Err(e) => return Err(e.into()),
        }
    }
    Ok(dir)
}

/// The host path of the new file `rel` under `root`, its folders created.
/// Anything already there (a symlink included) is an error.
pub(crate) async fn new_host_file_under(root: &Path, rel: &str) -> Result<PathBuf> {
    check_host_relative_path(rel).map_err(|e| refused(std::io::ErrorKind::InvalidInput, e))?;
    let (parent, name) = rel.rsplit_once('/').unwrap_or(("", rel));
    let local = create_host_dir_under(root, parent).await?.join(name);
    if tokio::fs::symlink_metadata(&local).await.is_ok() {
        return Err(taken(&local));
    }
    Ok(local)
}

fn taken(local: &Path) -> crate::Error {
    refused(
        std::io::ErrorKind::AlreadyExists,
        format!("{} already exists; it was not replaced", local.display()),
    )
}

/// Gives the finished `tmp` its name `local`, never replacing anything
/// there. A hard link fails when the name is taken, unlike a rename; where
/// the filesystem has no hard links the bytes are copied into a file created
/// exclusively. `tmp` is the caller's to remove.
pub(crate) async fn publish_new(tmp: &Path, local: &Path) -> Result<()> {
    match tokio::fs::hard_link(tmp, local).await {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Err(taken(local)),
        Err(_) => copy_new(tmp, local).await,
    }
}

async fn copy_new(tmp: &Path, local: &Path) -> Result<()> {
    let mut from = tokio::fs::File::open(tmp).await?;
    let mut to = match tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(local)
        .await
    {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Err(taken(local)),
        Err(e) => return Err(e.into()),
    };
    let copied = async {
        tokio::io::copy(&mut from, &mut to).await?;
        to.sync_all().await
    }
    .await;
    drop(to);
    if let Err(e) = copied {
        // Created above, so it is ours and incomplete.
        let _ = tokio::fs::remove_file(local).await;
        return Err(e.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_that_mean_something_else_on_any_host_are_refused() {
        for bad in [
            "",
            ".",
            "..",
            "...",
            "a/b",
            "/etc",
            r"..\..\Startup\x.bat",
            r"..\..\AppData\Roaming\x.bat",
            r"a\b",
            r"\x",
            r"\\server\share\x",
            r"\\?\C:\x",
            r"C:\evil.txt",
            "C:evil.txt",
            "C:",
            "note.txt:stream",
            "nul\0byte",
            "tab\tname",
            "line\nbreak",
            "\x1b[2J.txt",
            "del\x7f",
            "c1\u{85}",
            "a.",
            "a ",
            ".. ",
            "CON",
            "con",
            "PRN",
            "Aux.c",
            "NUL.txt",
            "nul.tar.gz",
            "NUL .txt",
            "COM0",
            "LPT0",
            "com0.txt",
            "COM1",
            "com9.log",
            "LPT1",
            "lpt9.txt",
            "COM\u{b9}",
            "CONIN$",
            "conout$.txt",
        ] {
            assert!(check_host_component(bad).is_err(), "{bad:?}");
        }
        for good in [
            "a.txt",
            ".env",
            "..a",
            "a..b",
            "a b",
            "CONSOLE",
            "com",
            "COM10",
            "nullable.rs",
            "auxiliary",
            "r\u{e9}sum\u{e9}.pdf",
        ] {
            assert_eq!(check_host_component(good), Ok(()), "{good:?}");
        }
    }

    #[test]
    fn every_component_of_a_relative_path_is_checked() {
        check_host_relative_path("a/b/c.txt").unwrap();
        for bad in [
            "",
            "/a",
            "a/",
            "a//b",
            "a/../b",
            "../a",
            "./a",
            r"a/..\..\x",
            "a/NUL.txt",
            "C:/x",
        ] {
            assert!(check_host_relative_path(bad).is_err(), "{bad:?}");
        }
    }

    fn kind(e: crate::Error) -> std::io::ErrorKind {
        match e {
            crate::Error::Io(e) => e.kind(),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_name_that_is_taken_is_never_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let tmp = dir.path().join("tmp");
        std::fs::write(&tmp, b"new").unwrap();
        let mine = dir.path().join("mine");
        std::fs::write(&mine, b"mine").unwrap();
        for r in [publish_new(&tmp, &mine).await, copy_new(&tmp, &mine).await] {
            assert_eq!(kind(r.unwrap_err()), std::io::ErrorKind::AlreadyExists);
        }
        assert_eq!(std::fs::read(&mine).unwrap(), b"mine");
        publish_new(&tmp, &dir.path().join("linked")).await.unwrap();
        copy_new(&tmp, &dir.path().join("copied")).await.unwrap();
        for f in ["linked", "copied"] {
            assert_eq!(std::fs::read(dir.path().join(f)).unwrap(), b"new", "{f}");
        }
    }

    #[tokio::test]
    async fn folders_are_reused_and_a_file_in_the_way_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let want = dir.path().join("a").join("b");
        for _ in 0..2 {
            let got = create_host_dir_under(dir.path(), "a/b").await.unwrap();
            assert_eq!(got, want);
            assert!(got.is_dir());
        }
        std::fs::write(dir.path().join("f"), b"x").unwrap();
        let e = create_host_dir_under(dir.path(), "f/b").await.unwrap_err();
        assert_eq!(kind(e), std::io::ErrorKind::AlreadyExists);
        let e = create_host_dir_under(dir.path(), r"..\x")
            .await
            .unwrap_err();
        assert_eq!(kind(e), std::io::ErrorKind::InvalidInput);
    }
}
