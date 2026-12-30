// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Drive keys and the layout.
//!
//! A key is a relative, `/`-separated path: no leading slash, no `.` or `..`
//! component, no empty component, no backslash, no control character. A
//! key ending in `/` names a folder (a prefix). The three top-level areas
//! are `public/`, `agents/<agent>/` and `spaces/<space>/`.
//!
//! A new name must also be one Windows can hold ([`check_portable`]): no
//! `:` and no device name. On Windows such a key is not a key at all. Other
//! systems can still read, update and remove a file that has one from
//! before.

use crate::{Error, Result};

/// Longest key accepted (S3's limit is 1024 bytes).
pub const MAX_KEY: usize = 1024;

/// The public area.
pub const PUBLIC: &str = "public/";
/// The agents area.
pub const AGENTS: &str = "agents/";
/// The Spaces area.
pub const SPACES: &str = "spaces/";
/// Named volumes: `volumes/<name>/`, shared by the Spaces that mount them.
pub const VOLUMES: &str = "volumes/";

/// Normalizes a user-supplied path to a key. `""` and `"/"` are the root.
/// A trailing `/` is kept (it names a folder).
pub fn normalize(p: &str) -> Result<String> {
    let trimmed = p.trim();
    let folder = trimmed.ends_with('/') && trimmed.len() > 1;
    let body = trimmed.trim_start_matches('/').trim_end_matches('/');
    if body.is_empty() {
        return Ok(String::new());
    }
    check_components(body, cfg!(windows))?;
    let mut key = body.to_string();
    if folder {
        key.push('/');
    }
    if key.len() > MAX_KEY {
        return Err(Error::Invalid(format!("path longer than {MAX_KEY} bytes")));
    }
    Ok(key)
}

/// Whether every component of `body` (no leading or trailing `/`) can be
/// part of a key; `windows` adds what Windows resolves to something else.
pub(crate) fn check_components(body: &str, windows: bool) -> Result<()> {
    for c in body.split('/') {
        let problem = if c.is_empty() || c == "." || c == ".." {
            Some("empty, `.` or `..` components are not allowed")
        } else if c.contains('\\') {
            Some("use / as the separator")
        } else if c.chars().any(|ch| ch.is_control()) {
            Some("control characters")
        } else if windows {
            windows_problem(c)
        } else {
            None
        };
        if let Some(why) = problem {
            return Err(Error::Invalid(format!("{body:?}: {why}")));
        }
    }
    Ok(())
}

/// Why Windows would not take `component` for a plain file name.
fn windows_problem(component: &str) -> Option<&'static str> {
    // `C:x` is a path on another drive and `x:y` a stream of `x`.
    if component.contains(':') {
        return Some("`:` is not allowed in a name");
    }
    // A device keeps its name under any extension: `NUL.txt` is `NUL`.
    let stem = component.split('.').next().unwrap_or("").trim_end();
    let stem = stem.to_ascii_uppercase();
    let numbered = |port: &str| {
        stem.strip_prefix(port).is_some_and(|n| {
            matches!(
                n,
                "1" | "2"
                    | "3"
                    | "4"
                    | "5"
                    | "6"
                    | "7"
                    | "8"
                    | "9"
                    | "\u{b9}"
                    | "\u{b2}"
                    | "\u{b3}"
            )
        })
    };
    let device = matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || numbered("COM")
        || numbered("LPT");
    device.then_some("a device name on Windows")
}

/// Refuses a key that a Windows machine sharing the volume could not hold.
/// Every new name is checked with this, on every system.
pub fn check_portable(key: &str) -> Result<()> {
    check_components(key.trim_end_matches('/'), true)
}

/// Refuses `key` when [`normalize`] takes it for another one (a space around
/// the whole of it): a change to it would land on that other file.
pub(crate) fn check_exact(key: &str) -> Result<()> {
    if normalize(key)? == key {
        return Ok(());
    }
    Err(Error::Invalid(format!(
        "{key:?}: a name may not start or end with a space"
    )))
}

/// The part of `key` below `folder` (ending in `/`, or `""`), which holds it.
/// Counted in components, not bytes: a disk that ignores case or how an
/// accent is written lists a folder's files under the spelling they were
/// stored with, whatever the caller asked for, and that may be longer or
/// shorter.
pub(crate) fn below<'a>(key: &'a str, folder: &str) -> &'a str {
    let depth = folder.matches('/').count();
    key.splitn(depth + 1, '/').nth(depth).unwrap_or("")
}

/// Normalizes to a folder key (always ending in `/`, or `""` for the root).
pub fn folder(p: &str) -> Result<String> {
    let k = normalize(p)?;
    Ok(if k.is_empty() || k.ends_with('/') {
        k
    } else {
        format!("{k}/")
    })
}

/// Whether `name` is a valid agent name: 1 to 63 of `[a-z0-9._-]`, starting
/// with a letter or digit, and not a device name on Windows.
pub fn valid_agent_name(name: &str) -> bool {
    let b = name.as_bytes();
    !b.is_empty()
        && b.len() <= 63
        && b[0].is_ascii_alphanumeric()
        && b.iter().all(|c| {
            c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'.' | b'_' | b'-')
        })
        && windows_problem(name).is_none()
}

/// Whether `name` is a valid named volume: the rules of an agent name
/// (1 to 63 of `[a-z0-9._-]`, starting with a letter or digit).
pub fn valid_volume_name(name: &str) -> bool {
    valid_agent_name(name) && !name.ends_with('.')
}

/// The folder of named volume `name`: `volumes/<name>/`.
pub fn volume_folder(name: &str) -> Result<String> {
    if !valid_volume_name(name) {
        return Err(Error::Invalid(format!(
            "volume name {name:?}: use 1-63 of a-z, 0-9, `.`, `_`, `-`, starting with a letter or digit"
        )));
    }
    Ok(format!("{VOLUMES}{name}/"))
}

/// The folder a mount of `name` (inside it, `subpath`) covers:
/// `volumes/<name>/<subpath>/`. The subpath is relative; `..` is refused.
pub fn volume_mount_folder(name: &str, subpath: &str) -> Result<String> {
    let base = volume_folder(name)?;
    let sub = subpath.trim().trim_matches('/');
    if sub.is_empty() {
        return Ok(base);
    }
    folder(&format!("{base}{sub}"))
}

/// An agent's home folder: `agents/<name>/`.
pub fn agent_home(name: &str) -> Result<String> {
    if !valid_agent_name(name) {
        return Err(Error::Invalid(format!(
            "agent name {name:?}: use 1-63 of a-z, 0-9, `.`, `_`, `-`"
        )));
    }
    Ok(format!("{AGENTS}{name}/"))
}

/// The folder name for a Space id: `local:work` is `local-work`,
/// `relay:0123` is `relay-0123`. Anything outside `[A-Za-z0-9._-]` becomes
/// `-`.
pub fn space_folder_name(space_id: &str) -> String {
    let s: String = space_id
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let s = s.trim_matches('-').to_string();
    if s.is_empty() { "space".into() } else { s }
}

/// The id a Space's folder is named after: its id and its immutable `uid`
/// (see [`valid_uid`]), as `local:work--0a1b2c3d`. Hand this to
/// [`space_folder`] and [`space_folder_name`] (and to the access
/// [`crate::Context`]) in place of the bare Space id: a Space made later
/// under the same name has another `uid`, so it starts with an empty folder,
/// and two ids that clean up to the same name stay apart. An empty `uid`
/// gives the bare id (a Space from before folders had ids).
pub fn space_volume_id(space_id: &str, uid: &str) -> String {
    if uid.is_empty() {
        space_id.to_string()
    } else {
        format!("{space_id}{UID_SEP}{uid}")
    }
}

/// What comes between a Space's name and its id in its folder name.
pub const UID_SEP: &str = "--";

/// Whether `uid` is a Space uid: 8 lowercase hex digits.
pub fn valid_uid(uid: &str) -> bool {
    uid.len() == 8
        && uid
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The uid of a folder name made by [`space_volume_id`] (`None` for the old
/// layout, a folder with no id).
pub fn folder_uid(folder_name: &str) -> Option<&str> {
    let (_, uid) = folder_name.rsplit_once(UID_SEP)?;
    valid_uid(uid).then_some(uid)
}

/// A Space's folder: `spaces/<folder name>/`.
pub fn space_folder(space_id: &str) -> String {
    format!("{SPACES}{}/", space_folder_name(space_id))
}

/// The one form of every spelling of a key component that a filesystem may
/// treat as the same name, for comparing with a reserved name: case (APFS,
/// HFS+ and NTFS ignore it), the letters that fold to ASCII ones, characters
/// HFS+ ignores, the trailing dots and spaces Windows drops, and its `:`
/// stream suffix (`sessions:x` is a stream of `sessions`). Never store it: distinct names share a form.
pub fn fold_component(name: &str) -> String {
    let name = name.split_once(':').map_or(name, |(base, _)| base);
    let mut out = String::with_capacity(name.len());
    for c in name.trim_end_matches(['.', ' ']).chars() {
        match c {
            '\u{17f}' => out.push('s'),
            '\u{df}' | '\u{1e9e}' => out.push_str("ss"),
            '\u{ad}'
            | '\u{200b}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}'
            | '\u{fe00}'..='\u{fe0f}'
            | '\u{feff}' => {}
            c => out.extend(c.to_lowercase()),
        }
    }
    // Dots and spaces can also trail once the ignored characters are gone.
    out.truncate(out.trim_end_matches(['.', ' ']).len());
    out
}

/// The area a key is in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Area {
    /// The root or one of the area folders themselves.
    Root,
    Public,
    /// `agents/<name>/...`
    Agent(String),
    /// `spaces/<folder>/...`
    Space(String),
    /// Anything else at the top level (only the user reaches it).
    Other,
}

/// The area of a normalized key.
pub fn area(key: &str) -> Area {
    if key.is_empty() || key == AGENTS || key == SPACES {
        return Area::Root;
    }
    if key == PUBLIC || key.starts_with(PUBLIC) {
        return Area::Public;
    }
    let second = |rest: &str| rest.split('/').next().unwrap_or("").to_string();
    if let Some(rest) = key.strip_prefix(AGENTS) {
        return Area::Agent(second(rest));
    }
    if let Some(rest) = key.strip_prefix(SPACES) {
        return Area::Space(second(rest));
    }
    Area::Other
}

/// The parent folder of a key (`a/b/c` -> `a/b/`; `a` -> `""`).
pub fn parent(key: &str) -> String {
    let k = key.trim_end_matches('/');
    match k.rfind('/') {
        Some(i) => k[..=i].to_string(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_and_refuses_escapes() {
        assert_eq!(normalize("/public/a.md").unwrap(), "public/a.md");
        assert_eq!(normalize("public/docs/").unwrap(), "public/docs/");
        assert_eq!(normalize("").unwrap(), "");
        assert_eq!(normalize("/").unwrap(), "");
        for bad in ["a/../b", "a//b", "./a", "a\\b", "a/\u{7}/b"] {
            assert_eq!(
                normalize(bad).unwrap_err().tag(),
                "invalid_argument",
                "{bad}"
            );
        }
        assert!(normalize(&"a".repeat(MAX_KEY + 1)).is_err());
        assert_eq!(folder("agents/ada").unwrap(), "agents/ada/");
    }

    #[test]
    fn names_windows_resolves_elsewhere_are_not_portable() {
        for bad in [
            "C:x",
            "C:/dir/key",
            "public/C:x",
            "public/notes.md:stream",
            "public/a\\b",
            "\\\\host\\share\\x",
            "public/nul\0",
            "public/NUL",
            "public/nul.txt",
            "public/Con/x",
            "public/aux .c",
            "public/com1",
            "public/LPT9.log",
            "public/com\u{b9}",
            "public/conin$",
            "/public/x",
            "public/../x",
        ] {
            let e = check_portable(bad).unwrap_err();
            assert_eq!(e.tag(), "invalid_argument", "{bad:?}");
        }
        for good in [
            "public/console.log",
            "public/com10",
            "public/comet",
            "public/null",
            "public/.env",
            "public/a b (1).tar.gz",
            "public/caf\u{e9}/",
            "spaces/local-work--0a1b2c3d/out.txt",
        ] {
            check_portable(good).unwrap();
            normalize(good).unwrap();
        }
        // Windows does not even address them; elsewhere a file that has
        // such a name from before stays within reach.
        assert_eq!(normalize("public/C:x").is_err(), cfg!(windows));
        assert_eq!(normalize("public/nul.txt").is_err(), cfg!(windows));
        assert!(!valid_agent_name("nul"));
        assert!(!valid_volume_name("com1.data"));
    }

    #[test]
    fn spellings_of_one_name_fold_together() {
        for s in [
            "sessions",
            "Sessions",
            "SESSIONS",
            "sessions.",
            "Sessions. .",
            "\u{17f}e\u{17f}sions",
            "se\u{df}ions",
            "SE\u{1e9e}IONS",
            "ses\u{200c}sions",
            "sessions.\u{feff}",
            "sessions::$INDEX_ALLOCATION",
            "sessions:stream",
            "Sessions.:stream:$DATA",
        ] {
            assert_eq!(fold_component(s), "sessions", "{s:?}");
        }
        assert_eq!(fold_component("thread:alt"), "thread");
        assert_eq!(fold_component("s:essions"), "s");
        for s in [
            "session",
            "sessions2",
            "sessions.md",
            "sessions.md:x",
            "my sessions",
            "s:essions",
        ] {
            assert_ne!(fold_component(s), "sessions", "{s:?}");
        }
    }

    #[test]
    fn volume_names_and_mount_folders() {
        assert!(valid_volume_name("shared"));
        assert!(valid_volume_name("my-data.v2"));
        assert!(!valid_volume_name("Shared"));
        assert!(!valid_volume_name("a/b"));
        assert!(!valid_volume_name("x."));
        assert!(!valid_volume_name(""));
        assert_eq!(volume_folder("shared").unwrap(), "volumes/shared/");
        assert_eq!(
            volume_mount_folder("shared", "").unwrap(),
            "volumes/shared/"
        );
        assert_eq!(
            volume_mount_folder("shared", "/data/in/").unwrap(),
            "volumes/shared/data/in/"
        );
        assert!(volume_mount_folder("shared", "../other").is_err());
        assert!(volume_mount_folder("shared", "a/../../x").is_err());
        assert!(volume_mount_folder("../x", "").is_err());
        assert_eq!(area("volumes/shared/a"), Area::Other);
    }

    #[test]
    fn areas_and_names() {
        assert_eq!(area("public/x"), Area::Public);
        assert_eq!(
            area("agents/ada/memory/MEMORY.md"),
            Area::Agent("ada".into())
        );
        assert_eq!(area("agents/ada/"), Area::Agent("ada".into()));
        assert_eq!(
            area("spaces/local-work/out.txt"),
            Area::Space("local-work".into())
        );
        assert_eq!(area("agents/"), Area::Root);
        assert_eq!(area("elsewhere/x"), Area::Other);
        assert!(valid_agent_name("ada"));
        assert!(valid_agent_name("research-bot.2"));
        assert!(!valid_agent_name("Ada"));
        assert!(!valid_agent_name("-x"));
        assert!(!valid_agent_name("a/b"));
        assert!(agent_home("../x").is_err());
        assert_eq!(space_folder("local:work"), "spaces/local-work/");
        assert_eq!(space_folder("relay:0123abcd"), "spaces/relay-0123abcd/");
        assert_eq!(
            space_folder("direct:10.0.0.5:3211"),
            "spaces/direct-10.0.0.5-3211/"
        );
        // The folder carries the Space's immutable id.
        let v = space_volume_id("local:work", "0a1b2c3d");
        assert_eq!(space_folder(&v), "spaces/local-work--0a1b2c3d/");
        assert_eq!(folder_uid("local-work--0a1b2c3d"), Some("0a1b2c3d"));
        assert_eq!(folder_uid("local-work"), None);
        assert_eq!(folder_uid("local-work--zzzzzzzz"), None);
        assert_eq!(space_volume_id("local:work", ""), "local:work");
        // Two ids that clean up to one name stay apart by their uid.
        assert_ne!(
            space_folder(&space_volume_id("local:a b", "00000001")),
            space_folder(&space_volume_id("local:a-b", "00000002"))
        );
        assert_eq!(parent("a/b/c"), "a/b/");
        assert_eq!(parent("a"), "");
    }
}
