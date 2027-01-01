//! The build context: which files a `COPY` / `ADD` copies, where they land,
//! and what their contents hash to (the cache key of the layer).
//!
//! Semantics follow Docker's: sources are paths (or globs) relative to the
//! context directory and may not leave it; `.dockerignore` (patterns anchored
//! at the context root, `!` re-includes, `**` crosses directories) removes
//! files from the context; a directory source copies its contents; a file
//! lands at `dest` when `dest` does not end in `/` and there is one source,
//! else inside `dest`; symlinks are copied as symlinks; `ADD` unpacks a local
//! tar archive into `dest`.

use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};

use ignore::gitignore::{Gitignore, GitignoreBuilder};
use sha2::{Digest, Sha256};

use crate::error::{Error, Result};

/// Most files one `COPY` may copy (a mistaken `/` must not be unbounded).
pub const MAX_COPY_ENTRIES: usize = 200_000;

/// One thing a `COPY` creates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CopyEntry {
    /// Absolute path in the image.
    pub dest: String,
    /// `chmod`-style permission bits.
    pub mode: u32,
    pub kind: EntryKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum EntryKind {
    File {
        host: PathBuf,
        sha256: String,
        size: u64,
    },
    Dir,
    Symlink {
        target: String,
    },
    /// A local tar archive unpacked into `dest` (a directory).
    Archive {
        host: PathBuf,
        sha256: String,
        size: u64,
    },
}

impl CopyEntry {
    /// The entry as stable text for the layer's cache key.
    pub fn key_text(&self) -> String {
        match &self.kind {
            EntryKind::File { sha256, size, .. } => {
                format!("f {} {:o} {size} {sha256}", self.dest, self.mode)
            }
            EntryKind::Dir => format!("d {} {:o}", self.dest, self.mode),
            EntryKind::Symlink { target } => format!("l {} {target}", self.dest),
            EntryKind::Archive { sha256, size, .. } => {
                format!("a {} {size} {sha256}", self.dest)
            }
        }
    }
}

/// Patterns of `<context>/.dockerignore`, as Docker reads them.
#[derive(Default)]
pub(super) struct DockerIgnore {
    patterns: Option<Gitignore>,
    /// The parts of each `!` pattern, between its slashes.
    again: Vec<Vec<String>>,
}

impl DockerIgnore {
    /// An error when the file is there but can't be read or understood:
    /// going on would copy what it keeps out (keys, `.env`) into the image.
    pub fn load(context: &Path) -> Result<Self> {
        match std::fs::read_to_string(context.join(".dockerignore")) {
            Ok(text) => Self::parse(context, &text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(Error::invalid(format!(".dockerignore can't be read: {e}"))),
        }
    }

    fn parse(context: &Path, text: &str) -> Result<Self> {
        let bad = |line: &str, e: ignore::Error| {
            Error::invalid(format!(".dockerignore: {line:?} is not a pattern: {e}"))
        };
        let mut b = GitignoreBuilder::new(context);
        let mut any = false;
        let mut again = Vec::new();
        // A UTF-8 BOM some editors write is not part of the first pattern.
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        for raw in text.lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (neg, pat) = match line.strip_prefix('!') {
                Some(p) => (true, p.trim()),
                None => (false, line),
            };
            // Docker anchors every pattern at the context root.
            let pat = pat.trim_start_matches('/');
            let pat = pat.strip_prefix("./").unwrap_or(pat);
            if pat.is_empty() {
                continue;
            }
            let line = format!("{}/{pat}", if neg { "!" } else { "" });
            b.add_line(None, &line).map_err(|e| bad(raw, e))?;
            any = true;
            if neg {
                let parts = pat.split('/').filter(|p| !p.is_empty());
                again.push(parts.map(str::to_string).collect());
            }
        }
        if !any {
            return Ok(Self::default());
        }
        let patterns = b.build().map_err(|e| bad("the file", e))?;
        Ok(Self {
            patterns: Some(patterns),
            again,
        })
    }

    /// Whether `rel` (a context-relative path) is excluded, itself or by
    /// an excluded parent directory.
    pub fn excludes(&self, context: &Path, rel: &str, is_dir: bool) -> bool {
        match &self.patterns {
            Some(g) => g
                .matched_path_or_any_parents(context.join(rel), is_dir)
                .is_ignore(),
            None => false,
        }
    }

    /// Whether a `!` pattern may name something below the directory `rel`.
    /// Only then is an excluded one looked into: it may be huge
    /// (`node_modules`) or not readable.
    fn includes_below(&self, rel: &str) -> bool {
        self.again.iter().any(|pattern| {
            let mut parts = pattern.iter();
            for name in rel.split('/') {
                match parts.next().map(String::as_str) {
                    Some("**") => return true,
                    Some(part) if part == name || part.contains(['*', '?', '[', '{', '\\']) => {}
                    _ => return false,
                }
            }
            parts.next().is_some()
        })
    }
}

fn file_sha(path: &Path) -> Result<(String, u64)> {
    use std::io::Read;
    let mut f = std::fs::File::open(path)
        .map_err(|e| Error::invalid(format!("{}: {e}", path.display())))?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    let mut size = 0u64;
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
        size += n as u64;
    }
    Ok((hex::encode(h.finalize()), size))
}

#[cfg(unix)]
fn mode_of(meta: &std::fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o7777
}

#[cfg(not(unix))]
fn mode_of(meta: &std::fs::Metadata) -> u32 {
    if meta.is_dir() { 0o755 } else { 0o644 }
}

/// Whether `name` is a tar archive `ADD` unpacks.
pub(super) fn is_archive(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    [
        ".tar", ".tar.gz", ".tgz", ".tar.bz2", ".tbz2", ".tbz", ".tar.xz", ".txz", ".tar.zst",
    ]
    .iter()
    .any(|e| n.ends_with(e))
}

fn clean_source(src: &str) -> Result<String> {
    let s = src.trim_start_matches("./").trim_start_matches('/');
    let mut parts: Vec<&str> = Vec::new();
    for c in Path::new(s).components() {
        match c {
            Component::Normal(p) => parts.push(p.to_str().unwrap_or("")),
            Component::CurDir => {}
            Component::ParentDir => {
                return Err(Error::invalid(format!(
                    "COPY source {src:?} is outside the build context"
                )));
            }
            _ => {}
        }
    }
    Ok(parts.join("/"))
}

fn has_glob(s: &str) -> bool {
    s.contains(['*', '?', '['])
}

/// The context's paths under `rel`, a directory before what it holds, not
/// following symlinks. An excluded directory is there only for what a `!`
/// pattern includes again under it.
fn walk(context: &Path, rel: &str, ignore: &DockerIgnore, out: &mut Vec<String>) -> Result<()> {
    let abs = if rel.is_empty() {
        context.to_path_buf()
    } else {
        context.join(rel)
    };
    let mut entries: Vec<_> = std::fs::read_dir(&abs)
        .map_err(|e| Error::invalid(format!("{}: {e}", abs.display())))?
        .collect::<std::io::Result<_>>()?;
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let name = e.file_name().to_string_lossy().to_string();
        let child = if rel.is_empty() {
            name
        } else {
            format!("{rel}/{name}")
        };
        let ft = e.file_type()?;
        let is_dir = ft.is_dir();
        let excluded = ignore.excludes(context, &child, is_dir);
        if excluded && !(is_dir && ignore.includes_below(&child)) {
            continue;
        }
        let at = out.len();
        out.push(child.clone());
        if out.len() > MAX_COPY_ENTRIES {
            return Err(Error::invalid(format!(
                "COPY would copy more than {MAX_COPY_ENTRIES} files; narrow the source or add a .dockerignore"
            )));
        }
        if is_dir {
            walk(context, &child, ignore, out)?;
            if excluded && out.len() == at + 1 {
                out.pop();
            }
        }
    }
    Ok(())
}

fn join_dest(dest: &str, rel: &str) -> String {
    if rel.is_empty() {
        dest.trim_end_matches('/').to_string()
    } else {
        format!("{}/{}", dest.trim_end_matches('/'), rel)
    }
}

fn entry_for(context: &Path, rel: &str, dest: String) -> Result<CopyEntry> {
    let abs = context.join(rel);
    let meta = std::fs::symlink_metadata(&abs)
        .map_err(|e| Error::invalid(format!("{}: {e}", abs.display())))?;
    let ft = meta.file_type();
    if ft.is_symlink() {
        let target = std::fs::read_link(&abs)?.to_string_lossy().to_string();
        return Ok(CopyEntry {
            dest,
            mode: 0o777,
            kind: EntryKind::Symlink { target },
        });
    }
    if ft.is_dir() {
        return Ok(CopyEntry {
            dest,
            mode: mode_of(&meta),
            kind: EntryKind::Dir,
        });
    }
    if !ft.is_file() {
        return Err(Error::invalid(format!(
            "{}: not a regular file, directory or symlink",
            abs.display()
        )));
    }
    let (sha256, size) = file_sha(&abs)?;
    Ok(CopyEntry {
        dest,
        mode: mode_of(&meta),
        kind: EntryKind::File {
            host: abs,
            sha256,
            size,
        },
    })
}

/// Refuses a source reached through a symlink that leads out of the context
/// (`link/key` with `link -> ~/.ssh`): a checkout must not name this
/// computer's own files. The source itself may be a symlink; it is copied as
/// one.
fn within_context(context: &Path, abs: &Path, src: &str) -> Result<()> {
    let folder = abs.parent().unwrap_or(context);
    if !folder.canonicalize()?.starts_with(context.canonicalize()?) {
        return Err(Error::invalid(format!(
            "COPY source {src:?} is outside the build context"
        )));
    }
    Ok(())
}

/// What `sources` (context-relative paths or globs) copy to `dest` (absolute
/// in the image), sorted. `unpack` is `ADD`.
pub(super) fn plan_copy(
    context: Option<&Path>,
    sources: &[String],
    dest: &str,
    unpack: bool,
) -> Result<Vec<CopyEntry>> {
    let verb = if unpack { "ADD" } else { "COPY" };
    let context = context.ok_or_else(|| {
        Error::invalid(format!(
            "{verb} {} needs a build context: pass the directory it is relative to",
            sources.join(" ")
        ))
    })?;
    let ignore = DockerIgnore::load(context)?;
    // Everything in the context, for globs.
    let mut universe: Option<Vec<String>> = None;
    // (matched relative path, is it a literal source)
    let mut matched: Vec<String> = Vec::new();
    for src in sources {
        let rel = clean_source(src)?;
        if has_glob(&rel) {
            if universe.is_none() {
                let mut all = Vec::new();
                walk(context, "", &ignore, &mut all)?;
                universe = Some(all);
            }
            let glob = globset::GlobBuilder::new(&rel)
                .literal_separator(true)
                .build()
                .map_err(|e| Error::invalid(format!("{verb} source {src:?}: {e}")))?
                .compile_matcher();
            let before = matched.len();
            for p in universe.as_ref().expect("walked") {
                if glob.is_match(p) {
                    matched.push(p.clone());
                }
            }
            if matched.len() == before {
                return Err(Error::invalid(format!(
                    "{verb} {src:?}: no files match in the build context (or .dockerignore excludes them)"
                )));
            }
        } else {
            let abs = context.join(&rel);
            let exists = std::fs::symlink_metadata(&abs).is_ok();
            let is_dir = abs.is_dir();
            let excluded = !rel.is_empty() && ignore.excludes(context, &rel, is_dir) && {
                let mut below = Vec::new();
                if is_dir && ignore.includes_below(&rel) {
                    within_context(context, &abs, src)?;
                    walk(context, &rel, &ignore, &mut below)?;
                }
                below.is_empty()
            };
            if !exists || excluded {
                return Err(Error::invalid(format!(
                    "{verb} {src:?}: not found in the build context (or excluded by .dockerignore)"
                )));
            }
            if !rel.is_empty() {
                within_context(context, &abs, src)?;
            }
            matched.push(rel);
        }
    }
    let multi = matched.len() > 1;
    let into_dir = dest.ends_with('/') || multi;
    let mut out: Vec<CopyEntry> = Vec::new();
    for rel in &matched {
        let abs = context.join(rel);
        let meta = std::fs::symlink_metadata(&abs)
            .map_err(|e| Error::invalid(format!("{}: {e}", abs.display())))?;
        if meta.is_dir() {
            // A directory copies its contents into `dest`.
            out.push(CopyEntry {
                dest: join_dest(dest, ""),
                mode: mode_of(&meta),
                kind: EntryKind::Dir,
            });
            let mut inner = Vec::new();
            walk(context, rel, &ignore, &mut inner)?;
            for p in inner {
                let within = p.strip_prefix(rel).unwrap_or(&p).trim_start_matches('/');
                let within = if rel.is_empty() { p.as_str() } else { within };
                out.push(entry_for(context, &p, join_dest(dest, within))?);
            }
        } else if unpack && is_archive(rel) && meta.is_file() {
            let (sha256, size) = file_sha(&abs)?;
            let dir = join_dest(dest, "");
            out.push(CopyEntry {
                dest: if dir.is_empty() { "/".into() } else { dir },
                mode: 0o755,
                kind: EntryKind::Archive {
                    host: abs,
                    sha256,
                    size,
                },
            });
        } else {
            let base = rel.rsplit('/').next().unwrap_or(rel);
            let target = if into_dir {
                join_dest(dest, base)
            } else {
                dest.to_string()
            };
            out.push(entry_for(context, rel, target)?);
        }
        if out.len() > MAX_COPY_ENTRIES {
            return Err(Error::invalid(format!(
                "{verb} would copy more than {MAX_COPY_ENTRIES} files"
            )));
        }
    }
    // Later sources overwrite earlier ones at the same path.
    let mut seen = std::collections::BTreeMap::new();
    for (i, e) in out.iter().enumerate() {
        if !matches!(e.kind, EntryKind::Dir) {
            seen.insert(e.dest.clone(), i);
        }
    }
    let mut keep: Vec<CopyEntry> = out
        .into_iter()
        .enumerate()
        .filter(|(i, e)| matches!(e.kind, EntryKind::Dir) || seen.get(&e.dest) == Some(i))
        .map(|(_, e)| e)
        .collect();
    keep.sort_by(|a, b| a.dest.cmp(&b.dest));
    keep.dedup_by(|a, b| a.dest == b.dest && matches!(a.kind, EntryKind::Dir) && a.kind == b.kind);
    Ok(keep)
}

/// What [`pack`] makes of a `COPY`. The path lists are NUL-separated, a
/// directory with a `/` at its end: only the image knows which directories it
/// already has, and those keep their owner and mode.
pub(super) struct Packed {
    /// A tar stream rooted at `/` (paths without the leading slash, owned by
    /// root, parents created by the extraction).
    pub tar: Vec<u8>,
    /// What `--chown` applies to: the entries and the parents they need.
    pub owned: Vec<u8>,
    /// What `--chmod` applies to: the entries. A parent the extraction
    /// creates is no copy of anything and stays traversable.
    pub moded: Vec<u8>,
    /// The entries with `setuid` or `setgid` bits and their original mode, as
    /// `<octal>\0<path>\0` pairs: Linux `chown` strips those bits from a
    /// regular file, so `COPY --chown` has to set them back after the chown
    /// and before any `--chmod` (which is the user's last word).
    pub setid: Vec<u8>,
}

/// Packs `entries`. `Archive` entries are not included (they travel as their
/// own file).
pub(super) fn pack(entries: &[CopyEntry]) -> Result<Packed> {
    let mut tar = tar::Builder::new(Vec::new());
    tar.mode(tar::HeaderMode::Deterministic);
    let mut moded = Vec::new();
    let mut setid = Vec::new();
    let mut parents = BTreeSet::new();
    for e in entries {
        let name = e.dest.trim_start_matches('/');
        if name.is_empty() {
            continue;
        }
        // Only regular files need the restore. On Linux, root `chown`
        // clears `S_ISUID`/`S_ISGID` on regular files; a directory's
        // setgid is left alone. And (unlike `owned` and `moded`) `setid`
        // runs without the existing-directories filter, so a chmod on a
        // directory entry could rewrite a directory the image already
        // has.
        if matches!(e.kind, EntryKind::File { .. }) && e.mode & 0o6000 != 0 {
            setid.extend_from_slice(format!("{:o}", e.mode & 0o7777).as_bytes());
            setid.push(0);
            setid.extend_from_slice(e.dest.as_bytes());
            setid.push(0);
        }
        match &e.kind {
            EntryKind::Dir => {
                let mut h = tar::Header::new_gnu();
                h.set_entry_type(tar::EntryType::Directory);
                h.set_mode(e.mode);
                h.set_size(0);
                h.set_uid(0);
                h.set_gid(0);
                h.set_mtime(0);
                tar.append_data(&mut h, format!("{name}/"), std::io::empty())?;
            }
            EntryKind::File { host, sha256, size } => {
                let (now, len) = file_sha(host)?;
                if &now != sha256 || len != *size {
                    return Err(Error::invalid(format!(
                        "{} changed while the build was running",
                        host.display()
                    )));
                }
                let mut h = tar::Header::new_gnu();
                h.set_entry_type(tar::EntryType::Regular);
                h.set_mode(e.mode);
                h.set_size(*size);
                h.set_uid(0);
                h.set_gid(0);
                h.set_mtime(0);
                tar.append_data(&mut h, name, std::fs::File::open(host)?)?;
            }
            EntryKind::Symlink { target } => {
                let mut h = tar::Header::new_gnu();
                h.set_entry_type(tar::EntryType::Symlink);
                h.set_mode(0o777);
                h.set_size(0);
                h.set_uid(0);
                h.set_gid(0);
                h.set_mtime(0);
                tar.append_link(&mut h, name, target)?;
            }
            EntryKind::Archive { .. } => continue,
        }
        moded.extend_from_slice(e.dest.as_bytes());
        if matches!(e.kind, EntryKind::Dir) {
            moded.push(b'/');
        }
        moded.push(0);
        let mut path = e.dest.as_str();
        while let Some((parent, _)) = path.rsplit_once('/')
            && !parent.is_empty()
            && parents.insert(parent)
        {
            path = parent;
        }
    }
    for e in entries {
        if matches!(e.kind, EntryKind::Dir) {
            parents.remove(e.dest.as_str());
        }
    }
    let mut owned = Vec::new();
    for p in parents {
        owned.extend_from_slice(p.as_bytes());
        owned.extend_from_slice(b"/\0");
    }
    owned.extend_from_slice(&moded);
    Ok(Packed {
        tar: tar.into_inner()?,
        owned,
        moded,
        setid,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        let w = |p: &str, c: &str| {
            let f = d.path().join(p);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, c).unwrap();
        };
        w("hello.txt", "hi\n");
        w("app/main.py", "print(1)\n");
        w("app/lib/util.py", "x = 1\n");
        w("app/notes.md", "n\n");
        w("docs/a.md", "a\n");
        w("docs/sub/b.md", "b\n");
        d
    }

    fn dests(e: &[CopyEntry]) -> Vec<String> {
        e.iter().map(|e| e.dest.clone()).collect()
    }

    #[test]
    fn a_file_lands_at_dest_or_in_it() {
        let d = tree();
        let e = plan_copy(Some(d.path()), &["hello.txt".into()], "/srv/app/", false).unwrap();
        assert_eq!(dests(&e), ["/srv/app/hello.txt"]);
        let e = plan_copy(Some(d.path()), &["hello.txt".into()], "/srv/h.txt", false).unwrap();
        assert_eq!(dests(&e), ["/srv/h.txt"]);
        let e = plan_copy(Some(d.path()), &["./hello.txt".into()], "/srv", false).unwrap();
        assert_eq!(dests(&e), ["/srv"]);
    }

    #[test]
    fn a_directory_copies_its_contents() {
        let d = tree();
        let e = plan_copy(Some(d.path()), &["app".into()], "/opt/app", false).unwrap();
        assert_eq!(
            dests(&e),
            [
                "/opt/app",
                "/opt/app/lib",
                "/opt/app/lib/util.py",
                "/opt/app/main.py",
                "/opt/app/notes.md"
            ]
        );
        let all = plan_copy(Some(d.path()), &[".".into()], "/w", false).unwrap();
        assert!(dests(&all).contains(&"/w/app/lib/util.py".to_string()));
        assert!(dests(&all).contains(&"/w/hello.txt".to_string()));
    }

    #[test]
    fn globs_and_several_sources() {
        let d = tree();
        let e = plan_copy(Some(d.path()), &["docs/*.md".into()], "/d/", false).unwrap();
        assert_eq!(dests(&e), ["/d/a.md"]);
        let e = plan_copy(
            Some(d.path()),
            &["hello.txt".into(), "app/main.py".into()],
            "/d",
            false,
        )
        .unwrap();
        assert_eq!(dests(&e), ["/d/hello.txt", "/d/main.py"]);
        assert!(plan_copy(Some(d.path()), &["*.nope".into()], "/d/", false).is_err());
    }

    #[test]
    fn dockerignore_is_anchored_at_the_root() {
        let d = tree();
        std::fs::write(
            d.path().join(".dockerignore"),
            "*.md\n!docs/a.md\napp/lib\n",
        )
        .unwrap();
        let e = plan_copy(Some(d.path()), &[".".into()], "/w", false).unwrap();
        let got = dests(&e);
        // `*.md` matches at the root only; `app/notes.md` stays.
        assert!(got.contains(&"/w/app/notes.md".to_string()), "{got:?}");
        assert!(got.contains(&"/w/docs/a.md".to_string()), "{got:?}");
        assert!(!got.contains(&"/w/app/lib/util.py".to_string()), "{got:?}");
        std::fs::write(d.path().join(".dockerignore"), "**/*.md\n").unwrap();
        let e = plan_copy(Some(d.path()), &[".".into()], "/w", false).unwrap();
        assert!(!dests(&e).iter().any(|p| p.ends_with(".md")));
        // An excluded literal source is not found.
        let err = plan_copy(Some(d.path()), &["docs/a.md".into()], "/w/", false).unwrap_err();
        assert!(
            err.to_string().contains("excluded by .dockerignore"),
            "{err}"
        );
    }

    /// `*` and then what to keep, the usual way to write an allow list.
    #[test]
    fn dockerignore_includes_again_below_an_excluded_directory() {
        let d = tree();
        let ignore = |text: &str| std::fs::write(d.path().join(".dockerignore"), text).unwrap();
        let copy = |src: &str| plan_copy(Some(d.path()), &[src.into()], "/w/", false);
        ignore("*\n!app/lib/util.py\n!docs/*.md\n");
        let kept = [
            "/w",
            "/w/app",
            "/w/app/lib",
            "/w/app/lib/util.py",
            "/w/docs",
            "/w/docs/a.md",
        ];
        assert_eq!(dests(&copy(".").unwrap()), kept);
        assert_eq!(dests(&copy("docs/*.md").unwrap()), ["/w/a.md"]);
        assert_eq!(
            dests(&copy("app").unwrap()),
            ["/w", "/w/lib", "/w/lib/util.py"]
        );
        assert!(copy("app/main.py").is_err());
        assert!(copy("docs/sub").is_err());
        // The last pattern that matches decides.
        ignore("app\n!app/lib\napp/lib/util.py\n");
        let got = dests(&copy(".").unwrap());
        assert!(!got.iter().any(|p| p.ends_with(".py")), "{got:?}");
        assert!(got.contains(&"/w/app/lib".to_string()), "{got:?}");
    }

    /// An excluded directory is not looked into without need.
    #[test]
    fn only_a_pattern_for_something_below_opens_an_excluded_directory() {
        let d = tree();
        let ignore = DockerIgnore::parse(d.path(), "*\n!a.md\n!app/*/x\n!**/y/z\n!docs/").unwrap();
        assert!(ignore.includes_below("app"));
        assert!(ignore.includes_below("app/lib"));
        assert!(ignore.includes_below("docs"), "`**` is any folder");
        let ignore = DockerIgnore::parse(d.path(), "*\n!a.md\n!app/*/x\n!docs/").unwrap();
        for dir in ["a.md", "docs", "docs/sub", "node_modules", "app/lib/x"] {
            assert!(!ignore.includes_below(dir), "{dir}");
        }
    }

    /// What a `.dockerignore` keeps out never gets in because the file could
    /// not be read or a line of it was not understood.
    #[test]
    fn a_dockerignore_that_cannot_be_applied_stops_the_copy() {
        let d = tree();
        let file = d.path().join(".dockerignore");
        for damaged in [&b"app/lib\n# caf\xe9\n"[..], b"app/lib\nsecret[z-a]\n"] {
            std::fs::write(&file, damaged).unwrap();
            let e = plan_copy(Some(d.path()), &[".".into()], "/w", false).unwrap_err();
            assert!(e.to_string().contains(".dockerignore"), "{e}");
        }
        std::fs::remove_file(&file).unwrap();
        assert!(plan_copy(Some(d.path()), &[".".into()], "/w", false).is_ok());
    }

    /// Some editors on Windows start a file with a UTF-8 byte order mark. The
    /// first pattern counts all the same.
    #[test]
    fn a_dockerignore_with_a_byte_order_mark_keeps_its_first_pattern() {
        let d = tree();
        let file = d.path().join(".dockerignore");
        std::fs::write(&file, "\u{feff}hello.txt\r\napp/lib\r\n").unwrap();
        let got = dests(&plan_copy(Some(d.path()), &[".".into()], "/w", false).unwrap());
        assert!(!got.contains(&"/w/hello.txt".to_string()), "{got:?}");
        assert!(!got.contains(&"/w/app/lib/util.py".to_string()), "{got:?}");
        assert!(got.contains(&"/w/app/main.py".to_string()), "{got:?}");
        // The same for a first line that includes again.
        std::fs::write(&file, "\u{feff}!app/main.py\n").unwrap();
        let ignore = DockerIgnore::load(d.path()).unwrap();
        assert!(ignore.includes_below("app"));
    }

    #[test]
    fn sources_cannot_leave_the_context() {
        let d = tree();
        let e = plan_copy(Some(d.path()), &["../x".into()], "/w", false).unwrap_err();
        assert!(e.to_string().contains("outside the build context"), "{e}");
        assert!(plan_copy(None, &["a".into()], "/w", false).is_err());
        assert!(plan_copy(Some(d.path()), &["missing".into()], "/w", false).is_err());
    }

    #[test]
    fn content_changes_change_the_key_text() {
        let d = tree();
        let a = plan_copy(Some(d.path()), &["hello.txt".into()], "/h", false).unwrap();
        std::fs::write(d.path().join("hello.txt"), "changed\n").unwrap();
        let b = plan_copy(Some(d.path()), &["hello.txt".into()], "/h", false).unwrap();
        assert_ne!(a[0].key_text(), b[0].key_text());
        let c = plan_copy(Some(d.path()), &["hello.txt".into()], "/h", false).unwrap();
        assert_eq!(b[0].key_text(), c[0].key_text());
    }

    #[test]
    fn add_unpacks_local_archives() {
        let d = tree();
        std::fs::write(d.path().join("x.tar.gz"), b"not really").unwrap();
        let e = plan_copy(Some(d.path()), &["x.tar.gz".into()], "/opt/x", true).unwrap();
        assert!(matches!(e[0].kind, EntryKind::Archive { .. }));
        assert_eq!(e[0].dest, "/opt/x");
        let e = plan_copy(Some(d.path()), &["x.tar.gz".into()], "/", true).unwrap();
        assert_eq!(e[0].dest, "/");
        // COPY never unpacks.
        let e = plan_copy(Some(d.path()), &["x.tar.gz".into()], "/opt/x/", false).unwrap();
        assert!(matches!(e[0].kind, EntryKind::File { .. }));
    }

    #[test]
    fn packs_a_rooted_tar_owned_by_root() {
        let d = tree();
        let e = plan_copy(Some(d.path()), &["app".into()], "/opt/app", false).unwrap();
        let packed = pack(&e).unwrap();
        let mut ar = tar::Archive::new(&packed.tar[..]);
        let names: Vec<String> = ar
            .entries()
            .unwrap()
            .map(|e| e.unwrap().path().unwrap().display().to_string())
            .collect();
        assert!(names.contains(&"opt/app/main.py".to_string()), "{names:?}");
        assert!(names.contains(&"opt/app/lib/".to_string()), "{names:?}");
        let mut ar = tar::Archive::new(&packed.tar[..]);
        for e in ar.entries().unwrap() {
            let e = e.unwrap();
            assert_eq!(e.header().uid().unwrap(), 0);
        }
        assert!(packed.moded.starts_with(b"/opt/app/\0"));
    }

    #[test]
    fn lists_directories_apart_and_parents_only_for_the_owner() {
        let d = tree();
        let src = ["app".into(), "hello.txt".into()];
        let e = plan_copy(Some(d.path()), &src, "/opt/x/app/", false).unwrap();
        let packed = pack(&e).unwrap();
        let list = |l: &[u8]| -> Vec<String> {
            let text = String::from_utf8(l.to_vec()).unwrap();
            text.split_terminator('\0').map(String::from).collect()
        };
        let moded = list(&packed.moded);
        assert_eq!(moded[0], "/opt/x/app/");
        assert!(moded.contains(&"/opt/x/app/lib/".to_string()), "{moded:?}");
        assert!(moded.contains(&"/opt/x/app/hello.txt".to_string()));
        let owned = list(&packed.owned);
        assert_eq!(owned[..2], ["/opt/", "/opt/x/"]);
        assert_eq!(owned[2..], moded);
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_are_copied_not_followed() {
        let d = tree();
        std::os::unix::fs::symlink("hello.txt", d.path().join("link")).unwrap();
        let e = plan_copy(Some(d.path()), &["link".into()], "/l", false).unwrap();
        assert_eq!(
            e[0].kind,
            EntryKind::Symlink {
                target: "hello.txt".into()
            }
        );
    }

    /// A symlink in the context cannot reach this computer's other files; one
    /// that stays inside it works.
    #[cfg(unix)]
    #[test]
    fn sources_cannot_leave_the_context_through_a_symlink() {
        let d = tree();
        let other = tempfile::tempdir().unwrap();
        std::fs::create_dir(other.path().join("keys")).unwrap();
        std::fs::write(other.path().join("keys/id"), "secret").unwrap();
        std::os::unix::fs::symlink(other.path(), d.path().join("out")).unwrap();
        for src in ["out/keys/id", "out/keys", "./out/keys/"] {
            for unpack in [false, true] {
                let e = plan_copy(Some(d.path()), &[src.into()], "/w/", unpack).unwrap_err();
                assert!(e.to_string().contains("outside the build context"), "{e}");
            }
        }
        std::os::unix::fs::symlink("app", d.path().join("in")).unwrap();
        let e = plan_copy(Some(d.path()), &["in/main.py".into()], "/w/", false).unwrap();
        assert_eq!(dests(&e), ["/w/main.py"]);
    }

    /// `setid` restoration is a regular-file thing. A directory with
    /// `setgid` such as `0o2755` (common on shared or macOS contexts) must
    /// not be in the list: Linux `chown` leaves a directory's setgid alone,
    /// and the list runs without the existing-directories filter, so a
    /// chmod on a directory that lands on one the image has (`/opt`) would
    /// rewrite its mode.
    #[cfg(unix)]
    #[test]
    fn setid_covers_regular_files_only() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("tool"), "").unwrap();
        std::fs::set_permissions(
            d.path().join("tool"),
            std::fs::Permissions::from_mode(0o4755),
        )
        .unwrap();
        std::fs::create_dir(d.path().join("shared")).unwrap();
        std::fs::set_permissions(
            d.path().join("shared"),
            std::fs::Permissions::from_mode(0o2755),
        )
        .unwrap();
        std::fs::write(d.path().join("shared/inside"), "").unwrap();
        let e = plan_copy(Some(d.path()), &[".".into()], "/opt", false).unwrap();
        let packed = pack(&e).unwrap();
        let list: Vec<String> = String::from_utf8(packed.setid)
            .unwrap()
            .split_terminator('\0')
            .map(String::from)
            .collect();
        assert!(
            list.windows(2)
                .any(|w| w[0] == "4755" && w[1] == "/opt/tool"),
            "expected the setuid file in setid: {list:?}"
        );
        assert!(
            !list.iter().any(|s| s == "/opt/shared"),
            "setgid directory must not be in setid (would clobber an image dir): {list:?}"
        );
        assert!(
            !list.iter().any(|s| s == "/opt"),
            "parent directory never appears in setid: {list:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn modes_are_the_sources() {
        use std::os::unix::fs::PermissionsExt;
        let d = tree();
        std::fs::set_permissions(
            d.path().join("hello.txt"),
            std::fs::Permissions::from_mode(0o750),
        )
        .unwrap();
        let e = plan_copy(Some(d.path()), &["hello.txt".into()], "/h", false).unwrap();
        assert_eq!(e[0].mode, 0o750);
    }
}
