// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The clipboard formats that offer one local file to other programs.

use std::path::Path;

use url::Url;

/// Every format a copied file is offered in, as `(target, contents)`.
///
/// File managers, browsers and editors read the file from a `file://` URI, so
/// the path must be percent-encoded: in a raw path `#` and `?` end the file
/// name and `%20` names a file with a space. The text formats carry the plain
/// path, for pasting into a terminal or a text field.
pub(crate) fn formats(path: &Path) -> Result<Vec<(&'static str, Vec<u8>)>, String> {
    let uri = Url::from_file_path(path)
        .map_err(|()| "clipboard file paths must be absolute".to_owned())?
        .to_string();
    let copied = format!("copy\n{uri}");
    let text = path.to_string_lossy();
    Ok([
        ("text/uri-list", uri.as_str()),
        ("x-special/gnome-copied-files", &copied),
        ("x-special/nautilus-clipboard", &copied),
        ("text/plain;charset=utf-8", &text),
        ("text/plain", &text),
        ("UTF8_STRING", &text),
        ("STRING", &text),
        ("TEXT", &text),
    ]
    .map(|(target, contents)| (target, contents.as_bytes().to_vec()))
    .into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt, path::PathBuf};

    fn contents(path: &Path, target: &str) -> String {
        let formats = formats(path).unwrap();
        let (_, bytes) = formats.iter().find(|(name, _)| *name == target).unwrap();
        String::from_utf8(bytes.clone()).unwrap()
    }

    fn pasted(uri: &str) -> PathBuf {
        let url = Url::parse(uri).unwrap();
        assert_eq!((url.query(), url.fragment()), (None, None), "{uri}");
        url.to_file_path().unwrap()
    }

    #[test]
    fn every_file_name_pastes_as_the_same_file() {
        for name in [
            "report.pdf",
            "Invoice #42.pdf",
            "what now?.txt",
            "100% done.txt",
            "a%20b.txt",
            "two\nlines.txt",
            "back\\slash.txt",
            "r\u{e9}sum\u{e9} \u{6771}\u{4eac}.txt",
        ] {
            let path = Path::new("/home/me/My Files").join(name);
            let uri = contents(&path, "text/uri-list");
            assert!(uri.bytes().all(|byte| byte.is_ascii_graphic()), "{uri}");
            assert_eq!(pasted(&uri), path, "{uri}");
            for target in [
                "x-special/gnome-copied-files",
                "x-special/nautilus-clipboard",
            ] {
                assert_eq!(contents(&path, target), format!("copy\n{uri}"));
            }
        }
    }

    #[test]
    fn a_name_that_is_not_utf8_pastes_as_the_same_file() {
        let path = Path::new("/home/me").join(OsStr::from_bytes(b"caf\xe9.txt"));
        let uri = contents(&path, "text/uri-list");
        assert_eq!(uri, "file:///home/me/caf%E9.txt");
        assert_eq!(pasted(&uri), path);
    }

    #[test]
    fn text_formats_keep_the_plain_path() {
        let path = Path::new("/home/me/Invoice #42 100%.pdf");
        for target in [
            "text/plain;charset=utf-8",
            "text/plain",
            "UTF8_STRING",
            "STRING",
            "TEXT",
        ] {
            assert_eq!(contents(path, target), path.to_str().unwrap(), "{target}");
        }
    }
}
